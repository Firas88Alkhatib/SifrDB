//! Test support: a simulated disk with a volatile write cache and crash modes, and a small database (`Db`) that drives
//! the engine the way the kernel will (7.3b): a log writer, a memtable, flushes, reads, crash and recovery.

#![allow(dead_code)]

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
};

use lsm::{
    BlockCache, CachedStep, Checkpoint, CommitError, CompactDone, CompactError, CompactStep, Compaction, Config,
    Engine, ExpiryRule, Flush, FlushDone, FlushError, FlushPlan, Found, Get, GetStep, Io, LevelConfig, Lookup,
    ReadDisk, RecoverError, Resolved, StepSort,
};
use wal::{
    AppendError, Crc32c, Resume, SealError, Writer,
    superblock::{Layout, Region},
};

pub const BLOCK: usize = 512;
pub const PAGE: usize = 4096;
const BPP: u64 = (PAGE / BLOCK) as u64;

/// The disk was cut off (the fault injected with [`SimDisk::fail_at`]): every later call fails too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dead;

/// What survives a crash of the volatile write cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashMode {
    /// Only what was flushed.
    LoseAll,
    /// Every write the device accepted (the failing one included).
    KeepAll,
    /// Each unflushed write kept or lost as a whole, at random.
    Subset(u64),
    /// Every unflushed write but the last kept; the last torn: a random subset of its 512-byte sectors.
    TornLast(u64),
    /// Each 512-byte sector of each unflushed write kept or lost at random (a device that reorders sectors).
    Sectors(u64),
}

impl CrashMode {
    pub fn all(seed: u64) -> [CrashMode; 5] {
        [
            CrashMode::LoseAll,
            CrashMode::KeepAll,
            CrashMode::Subset(seed),
            CrashMode::TornLast(seed),
            CrashMode::Sectors(seed),
        ]
    }
}

/// splitmix64.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// An in-memory disk of 512-byte blocks with a volatile write cache: writes are visible to reads at once but durable
/// only after a flush; [`crash`](Self::crash) keeps what a power loss would.
pub struct SimDisk {
    durable: Vec<u8>,
    view: Vec<u8>,
    /// Writes since the last flush, in order.
    cache: Vec<(usize, Vec<u8>)>,
    /// Calls to `write` and `flush` so far.
    events: u64,
    fail_at: Option<u64>,
    dead: bool,
    pub writes: u64,
    pub flushes: u64,
    pub reads: u64,
}

impl SimDisk {
    pub fn new(bytes: usize) -> Self {
        Self::from_image(vec![0; bytes])
    }

    pub fn from_image(image: Vec<u8>) -> Self {
        SimDisk {
            view: image.clone(),
            durable: image,
            cache: Vec::new(),
            events: 0,
            fail_at: None,
            dead: false,
            writes: 0,
            flushes: 0,
            reads: 0,
        }
    }

    /// Writes and flushes so far.
    pub fn events(&self) -> u64 {
        self.events
    }

    /// The `n`th write or flush from now on (1: the next) is where the power goes: a write is accepted into the cache
    /// (it may land) and fails, a flush fails without flushing; then every call fails.
    pub fn fail_in(&mut self, n: u64) {
        self.fail_at = Some(self.events + n);
    }

    pub fn is_dead(&self) -> bool {
        self.dead
    }

    fn event(&mut self) -> Result<(), Dead> {
        if self.dead {
            return Err(Dead);
        }
        self.events += 1;
        if self.fail_at == Some(self.events) {
            self.dead = true;
        }
        Ok(())
    }

    pub fn write(&mut self, lba: u64, bytes: &[u8]) -> Result<(), Dead> {
        assert_eq!(bytes.len() % BLOCK, 0, "whole blocks");
        self.event()?;
        let at = lba as usize * BLOCK;
        assert!(at + bytes.len() <= self.view.len(), "write past the disk: {lba} + {}", bytes.len());
        self.view[at..at + bytes.len()].copy_from_slice(bytes);
        self.cache.push((at, bytes.to_vec()));
        self.writes += 1;
        if self.dead { Err(Dead) } else { Ok(()) }
    }

    pub fn flush(&mut self) -> Result<(), Dead> {
        self.event()?;
        if self.dead {
            return Err(Dead);
        }
        // The cached writes, in order, are exactly what the view has over the durable image.
        for (at, bytes) in self.cache.drain(..) {
            self.durable[at..at + bytes.len()].copy_from_slice(&bytes);
        }
        self.flushes += 1;
        Ok(())
    }

    /// The disk after a power loss now: the durable image plus what `mode` keeps of the cached writes, in order.
    pub fn crash(&self, mode: CrashMode) -> SimDisk {
        let mut img = self.durable.clone();
        let n = self.cache.len();
        let seed = match mode {
            CrashMode::Subset(s) | CrashMode::TornLast(s) | CrashMode::Sectors(s) => s,
            _ => 0,
        };
        let mut rng = Rng(seed ^ (n as u64) << 32 ^ self.events);
        for (i, (at, bytes)) in self.cache.iter().enumerate() {
            let sectors: Vec<bool> = match mode {
                CrashMode::LoseAll => vec![false; bytes.len() / BLOCK],
                CrashMode::KeepAll => vec![true; bytes.len() / BLOCK],
                CrashMode::Subset(_) => vec![rng.below(2) == 0; bytes.len() / BLOCK],
                CrashMode::TornLast(_) if i + 1 < n => vec![true; bytes.len() / BLOCK],
                CrashMode::TornLast(_) | CrashMode::Sectors(_) => {
                    (0..bytes.len() / BLOCK).map(|_| rng.below(2) == 0).collect()
                }
            };
            for (s, keep) in sectors.into_iter().enumerate() {
                if keep {
                    img[at + s * BLOCK..at + (s + 1) * BLOCK].copy_from_slice(&bytes[s * BLOCK..(s + 1) * BLOCK]);
                }
            }
        }
        SimDisk::from_image(img)
    }

    /// The bytes now visible (tests that inspect the disk).
    pub fn view(&self) -> &[u8] {
        &self.view
    }

    pub fn view_mut(&mut self) -> &mut Vec<u8> {
        &mut self.view
    }
}

impl ReadDisk for SimDisk {
    type Error = Dead;

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Dead> {
        if self.dead {
            return Err(Dead);
        }
        let at = lba as usize * BLOCK;
        buf.copy_from_slice(&self.view[at..at + buf.len()]);
        self.reads += 1;
        Ok(())
    }
}

/// A small layout: page 0 the header, then the manifest, the log, the table area.
pub fn layout(manifest_pages: u64, wal_sectors: u64, table_pages: u64) -> Layout {
    let r = |start: u64, pages: u64| Region { start: start * BPP, blocks: pages * BPP };
    Layout {
        block_size: BLOCK as u32,
        manifest: r(1, manifest_pages),
        wal: r(1 + manifest_pages, wal_sectors),
        tables: r(1 + manifest_pages + wal_sectors, table_pages),
    }
}

pub fn disk_bytes(l: &Layout) -> usize {
    l.tables.end() as usize * BLOCK
}

pub fn config(l: Layout) -> Config {
    Config {
        layout: l,
        log_id: 0x51F2_0001,
        crc: Crc32c::SOFTWARE,
        hash_seed: 0xC0FFEE,
        bits_per_key: 10,
        restart_interval: 4,
    }
}

/// Batch sectors of the test log.
pub const WAL_BATCH: u32 = 4;

/// One write of the test database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op<'a> {
    Put(&'a [u8]),
    Delete,
    /// Appends to the key's value (an absent or deleted key counts as empty): a record relative to its base, like
    /// Redis's APPEND, logged as the suffix only.
    Append(&'a [u8]),
    /// A value with an expiry (SET with a TTL).
    PutEx(&'a [u8], u64),
    /// Changes the key's expiry (0: none; EXPIRE, PERSIST): a record relative to its base, like
    /// [`Append`](Self::Append); nothing for an absent key.
    Expire(u64),
}

impl<'a> Op<'a> {
    pub fn of(value: Option<&'a [u8]>) -> Self {
        value.map_or(Op::Delete, Op::Put)
    }

    /// The op as it is logged at `now`: an expiry already past is a delete (ADR 0013).
    pub fn at(self, now: u64) -> Self {
        match self {
            Op::PutEx(_, e) | Op::Expire(e) if e != 0 && e <= now => Op::Delete,
            op => op,
        }
    }
}

/// A value as stored: its bytes and its expiry (0: none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Val {
    pub data: Vec<u8>,
    pub expiry: u64,
}

impl Val {
    pub fn expired(&self, now: u64) -> bool {
        self.expiry != 0 && self.expiry <= now
    }
}

/// `v` as the tables take it (`None`: a tombstone).
pub fn lookup(v: &Option<Val>) -> Lookup<'_> {
    v.as_ref().map_or(Lookup::Deleted, |v| Lookup::Value { data: &v.data, expiry: v.expiry })
}

fn found(f: Found<'_>) -> Option<Val> {
    match f {
        Found::Value { data, expiry } => Some(Val { data: data.to_vec(), expiry }),
        Found::Deleted => None,
    }
}

/// A log record of the test database: `[op][key len u16][key][value]`, op 0 a put, 1 a delete, 2 an append, 3 a put
/// with its expiry (`u64`) before the value, 4 a change of the expiry (`u64`).
pub fn record(key: &[u8], op: Op<'_>) -> Vec<u8> {
    let (tag, expiry, bytes): (u8, Option<u64>, &[u8]) = match op {
        Op::Put(v) => (0, None, v),
        Op::Delete => (1, None, b""),
        Op::Append(s) => (2, None, s),
        Op::PutEx(v, e) => (3, Some(e), v),
        Op::Expire(e) => (4, Some(e), b""),
    };
    let mut r = vec![tag];
    r.extend_from_slice(&(key.len() as u16).to_le_bytes());
    r.extend_from_slice(key);
    if let Some(e) = expiry {
        r.extend_from_slice(&e.to_le_bytes());
    }
    r.extend_from_slice(bytes);
    r
}

pub fn parse_record(r: &[u8]) -> (&[u8], Op<'_>) {
    let klen = u16::from_le_bytes([r[1], r[2]]) as usize;
    let (key, rest) = (&r[3..3 + klen], &r[3 + klen..]);
    let op = match r[0] {
        0 => Op::Put(rest),
        1 => Op::Delete,
        2 => Op::Append(rest),
        t => {
            let (e, v) = rest.split_first_chunk::<8>().expect("an expiry");
            let e = u64::from_le_bytes(*e);
            if t == 3 { Op::PutEx(v, e) } else { Op::Expire(e) }
        }
    };
    (key, op)
}

/// `base` with `op` applied (an append keeps the base's expiry).
pub fn apply(base: Option<Val>, op: Op<'_>) -> Option<Val> {
    match op {
        Op::Put(v) => Some(Val { data: v.to_vec(), expiry: 0 }),
        Op::PutEx(v, expiry) => Some(Val { data: v.to_vec(), expiry }),
        Op::Delete => None,
        Op::Append(s) => {
            let mut v = base.unwrap_or(Val { data: Vec::new(), expiry: 0 });
            v.data.extend_from_slice(s);
            Some(v)
        }
        Op::Expire(expiry) => base.map(|v| Val { expiry, ..v }),
    }
}

/// The compactions' [`ExpiryRule`]: the database's clock; a key goes only if no memtable has it (the active one, the
/// frozen one of a running flush, the records of a batch being logged), and then only `refuse` asks in 256 aside. It
/// notes the keys it let go.
struct Rule<'a> {
    now: u64,
    mem: &'a Mem,
    frozen: &'a BTreeSet<Vec<u8>>,
    logging: &'a BTreeSet<Vec<u8>>,
    refuse: u64,
    rng: &'a Cell<u64>,
    dropped: &'a RefCell<BTreeSet<Vec<u8>>>,
}

impl ExpiryRule for Rule<'_> {
    fn now(&self) -> u64 {
        self.now
    }

    fn may_drop(&self, key: &[u8]) -> bool {
        let mut rng = Rng(self.rng.get());
        let refuse = rng.below(256) < self.refuse;
        self.rng.set(rng.0);
        if refuse || self.mem.contains_key(key) || self.frozen.contains(key) || self.logging.contains(key) {
            return false;
        }
        self.dropped.borrow_mut().insert(key.to_vec());
        true
    }
}

/// One entry of a table: its table's index in the version, its level, the key, the value or `None` for a
/// tombstone.
pub type TableEntry = (usize, u8, Vec<u8>, Option<Val>);

/// The memtable: key to value or tombstone.
pub type Mem = BTreeMap<Vec<u8>, Option<Val>>;

/// Counters of what a run did.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub flushes: u64,
    pub needs_flush: u64,
    pub wraps: u64,
    pub tables: u64,
    pub compactions: u64,
    /// Compactions into each level.
    pub into: [u64; lsm::LEVELS],
    pub restarts: u64,
    /// Flushes refused `NoSpace` that a forced compaction made room for.
    pub forced: u64,
    /// Flush commits refused `CommitError::Full` that a forced compaction made room for.
    pub manifest_full: u64,
    /// Flush commits refused `CommitError::Busy` (a running compaction's commit staged).
    pub commit_busy: u64,
    /// Running compactions a removal made stale.
    pub stale: u64,
    /// Compactions refused `NoSpace` and skipped (not forced, or `allow_full`).
    pub no_room: u64,
    /// Compactions that took a cheaper pick than the picker's (it did not fit).
    pub fallbacks: u64,
    /// Parts a split flush ended (no free run held its table whole).
    pub cuts: u64,
    /// Cleanups begun, their committed range steps, and those that ended with the final drop.
    pub cleanups: u64,
    pub cleanup_steps: u64,
    pub cleanups_done: u64,
    /// Cleanups advanced in steps ([`Db::step_running`]) that ran out of room and were abandoned (allowed: `no_room`
    /// counts compactions).
    pub cleanups_no_room: u64,
    /// Flushes let into the headroom ([`Opts::headroom_flush`]).
    pub headroom_flushes: u64,
    /// Expired values compactions and cleanups turned into tombstones.
    pub expired: u64,
    /// Shadow-mode cleanups that ran to their end, and those of them that set the baseline (the others emptied their
    /// bottom level).
    pub shadow_ends: u64,
    pub baselines: u64,
    /// Checks of [`Db::check_baseline`] with flagged tables in the version (the under-count check ran), and with the
    /// tables as a shadow-mode cleanup left them (the over-count check ran).
    pub flag_checks: u64,
    pub quiet_checks: u64,
    /// Cleanups that resumed an abandoned shadow-mode pass ([`Db::begin_cleanup`]): begun, of them with a table
    /// above the bottom level that came in after the pass first began, resumed ones that ran to their end (also
    /// those that found nothing left), and of those the ends with such a later table (it must stay unflagged).
    pub resumes: u64,
    pub resumes_with_later: u64,
    pub resumed_ends: u64,
    pub resumed_ends_with_later: u64,
    /// Checks of [`Db::check_baseline`] with flagged tables and entries moved under them since, and of those the
    /// ones where a flagged table held a key of the bottom level (the bound was needed).
    pub moved_checks: u64,
    pub moved_hits: u64,
}

/// How a test database runs its engine.
#[derive(Clone, Copy, Debug, Default)]
pub struct Opts {
    /// Replaces the engine's level config (`None`: `LevelConfig::for_area`, with the headroom on if `compact`).
    pub levels: Option<LevelConfig>,
    /// Compact after every flush until the picker has nothing to do.
    pub compact: bool,
    /// Block cache budget in bytes (0: none); reads go through it.
    pub cache: usize,
    /// Entries a compaction merges per step.
    pub budget: usize,
    /// A flush with no room even after a forced compaction sets [`Db::full`] and fails (`Err(Dead)`, nothing
    /// changed) instead of panicking, and a forced compaction refused `NoSpace` is skipped (else a panic).
    pub allow_full: bool,
    /// With `compact`: no compaction after each flush; the caller advances one ([`Db::step_running`]) between
    /// other ops, and flushes stall at `l0_stop` until compactions caught up.
    pub interleave: bool,
    /// With [`allow_full`](Self::allow_full): a flush no compaction or cleanup makes room for may go into the
    /// headroom while half of it stays free (the kernel's rule while full), before the flush is refused.
    pub headroom_flush: bool,
}

impl Opts {
    /// Compaction after every flush, the engine's level config.
    pub fn compacting() -> Opts {
        Opts { compact: true, budget: 64, ..Opts::default() }
    }

    /// Compaction with tiny tables and levels (ratio 2), so a few hundred KiB of data fill several levels, and
    /// small reads (several per table).
    pub fn tiny() -> Opts {
        let levels = LevelConfig {
            target_table_pages: 6,
            base_level_pages: 12,
            ratio: 2,
            l0_trigger: 2,
            l0_stop: 6,
            read_pages: 3,
            headroom: true,
        };
        Opts { levels: Some(levels), compact: true, budget: 16, ..Opts::default() }
    }

    /// No compaction and no headroom: flushes pile up in L0 (the 7.3a tests).
    pub fn l0_only(cfg: &Config) -> Opts {
        let levels = LevelConfig { headroom: false, ..LevelConfig::for_area(cfg.layout.table_pages()) };
        Opts { levels: Some(levels), ..Opts::default() }
    }
}

/// Where [`Db::drive`] left a compaction.
#[derive(Debug)]
pub enum Progress {
    Running,
    Done(CompactDone),
    /// A removal took one of its inputs: abandon it.
    Stale,
    /// An output found no room (a cleanup run by [`Db::cleanup`] with [`Opts::allow_full`]): abandon it.
    NoSpace,
}

/// A read of the tables left open across ops ([`Db::open_get`]).
pub struct OpenGet {
    pub key: &'static [u8],
    pub want: Option<Option<Val>>,
    pub get: Get<'static>,
}

/// The database: engine, log writer, memtable, over a [`SimDisk`].
pub struct Db {
    pub disk: SimDisk,
    pub engine: Engine,
    pub wal: Writer<Vec<u8>>,
    pub mem: Mem,
    /// LSN of the memtable's first record (0: empty).
    pub mem_min: u64,
    pub counts: Counts,
    /// Use the step sort at each flush (instead of the BTreeMap's order).
    pub step_sort: bool,
    /// The last recovery's records replayed and skipped.
    pub replayed: u64,
    pub skipped: u64,
    /// The last `write_batch`'s ops appended so far, and the counts at which it sealed a batch.
    pub appended: usize,
    pub sealed: Vec<usize>,
    pub opts: Opts,
    /// A flush found no room (only with [`Opts::allow_full`]).
    pub full: bool,
    /// The compaction running across ops ([`Opts::interleave`]).
    pub running: Option<Compaction>,
    /// [`Db::drive`] returns [`Progress::NoSpace`] instead of panicking.
    no_space_ok: bool,
    /// Pages of the largest flush so far (a cleanup leaves them free, as the kernel's leaves a flush's room).
    pub flush_pages: u64,
    /// The next flush may go into the headroom ([`Opts::headroom_flush`]).
    headroom_once: bool,
    /// The free pages cleanups leave (`None`: [`flush_pages`](Self::flush_pages)).
    pub cleanup_keep: Option<u64>,
    /// Reads left open across ops.
    pub gets: Vec<OpenGet>,
    /// The clock commands and compactions judge expiries by ([`Model::advance`]).
    pub now: u64,
    /// The keys of a flush's frozen memtable until its table is durable, and of a batch being logged.
    frozen: BTreeSet<Vec<u8>>,
    logging: BTreeSet<Vec<u8>>,
    /// How many in 256 of the expired keys the rule refuses although no memtable has them (as while a FLUSHALL
    /// waits), and its random state.
    pub refuse: u64,
    rng: Cell<u64>,
    /// Keys the rule let go since their last acknowledged write.
    pub dropped: RefCell<BTreeSet<Vec<u8>>>,
    /// The ids of the tables above the bottom level when the last cleanup began (its `S`).
    cleanup_upper: Vec<u64>,
    /// The ids of every table when a shadow-mode cleanup ended with nothing left to count: while the tables are
    /// these, no delete is new, whatever the time ([`check_baseline`](Self::check_baseline)).
    quiet: Option<Vec<u64>>,
    /// Where a shadow-mode cleanup abandoned partway stopped, with the tables above the bottom level and that level
    /// as they were at the abandon: the kernel's rule for resuming one (`kv::lsm`, `Upper`).
    resume: Option<(Upper, Vec<u8>)>,
    /// The cleanup that runs (or ran last) resumed an abandoned one.
    resumed: bool,
}

/// The ids of the tables above the deepest level holding tables, and that level.
type Upper = (Vec<u64>, usize);

/// A flush begun (its table id taken) and not yet written ([`Db::flush_begin`]).
pub struct HeldFlush {
    f: Flush,
    frozen: Mem,
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Some(c) = self.running.take() {
            c.abandon(&mut self.engine);
        }
    }
}

fn wal_writer(cfg: &Config, resume: Resume) -> Writer<Vec<u8>> {
    let wcfg = wal::Config::new(4096, cfg.layout.wal_sectors(), WAL_BATCH, cfg.log_id, cfg.crc).unwrap();
    let b = || vec![0u8; wcfg.batch_bytes()];
    Writer::new(wcfg, [b(), b()], resume).unwrap()
}

impl Db {
    /// A freshly formatted disk.
    pub fn format(cfg: Config) -> Db {
        Self::format_with(cfg, Opts::default())
    }

    /// Recovers the database from `disk`.
    pub fn recover(cfg: Config, disk: SimDisk) -> Result<Db, RecoverError<Dead>> {
        Self::recover_with(cfg, disk, Opts::default())
    }

    fn apply(&mut self, opts: Opts) {
        self.opts = opts;
        if let Some(l) = opts.levels {
            self.engine.set_level_config(l);
        } else if opts.compact {
            // The area's sizes with the headroom on (the engine's default leaves it off until the kernel compacts).
            let l = LevelConfig { headroom: true, ..*self.engine.level_config() };
            self.engine.set_level_config(l);
        }
        if opts.cache > 0 {
            self.engine.set_cache(BlockCache::new(opts.cache, None).unwrap());
        }
    }

    /// A freshly formatted disk, run as `opts` says.
    pub fn format_with(cfg: Config, opts: Opts) -> Db {
        let mut db = Self::format_raw(cfg);
        db.apply(opts);
        db
    }

    /// Recovers the database from `disk`, run as `opts` says.
    pub fn recover_with(cfg: Config, disk: SimDisk, opts: Opts) -> Result<Db, RecoverError<Dead>> {
        let mut db = Self::recover_raw(cfg, disk)?;
        db.apply(opts);
        Ok(db)
    }

    fn format_raw(cfg: Config) -> Db {
        let disk = SimDisk::new(disk_bytes(&cfg.layout));
        Db {
            disk,
            engine: Engine::format(cfg).unwrap(),
            wal: wal_writer(&cfg, Resume::FRESH),
            mem: Mem::new(),
            mem_min: 0,
            counts: Counts::default(),
            step_sort: false,
            replayed: 0,
            skipped: 0,
            appended: 0,
            sealed: Vec::new(),
            opts: Opts::default(),
            full: false,
            running: None,
            no_space_ok: false,
            flush_pages: 0,
            headroom_once: false,
            cleanup_keep: None,
            gets: Vec::new(),
            now: 0,
            frozen: BTreeSet::new(),
            logging: BTreeSet::new(),
            refuse: 0,
            rng: Cell::new(7),
            dropped: RefCell::default(),
            cleanup_upper: Vec::new(),
            quiet: None,
            resume: None,
            resumed: false,
        }
    }

    fn recover_raw(cfg: Config, mut disk: SimDisk) -> Result<Db, RecoverError<Dead>> {
        let mut mem = Mem::new();
        let mut mem_min = 0;
        let r = lsm::recover(cfg, WAL_BATCH, &mut disk)?;
        let rep = lsm::replay(&r, &mut disk, |tables, rec| {
            let mut buf = vec![0; rec.len()];
            rec.copy_to(&mut buf);
            let (k, op) = parse_record(&buf);
            if mem_min == 0 {
                mem_min = rec.lsn();
            }
            // A relative record's base: the memtable, else the tables.
            let base = match (op, mem.get(k)) {
                (Op::Append(_) | Op::Expire(_), Some(v)) => v.clone(),
                (Op::Append(_) | Op::Expire(_), None) => match tables.get(k)? {
                    Resolved::Value { data, expiry } => Some(Val { data: data.to_vec(), expiry }),
                    Resolved::Deleted | Resolved::Absent => None,
                },
                _ => None,
            };
            // An expiry is logged only for a key that has a value, and nothing may take that value away before the
            // record is in a table.
            assert!(base.is_some() || !matches!(op, Op::Expire(_)), "replay lost the base of {k:?}");
            mem.insert(k.to_vec(), apply(base, op));
            Ok(())
        })?;
        let wal = wal_writer(&cfg, rep.wal.resume());
        Ok(Db {
            disk,
            engine: r.engine,
            wal,
            mem,
            mem_min,
            counts: Counts::default(),
            step_sort: false,
            replayed: rep.replayed,
            skipped: rep.skipped,
            appended: 0,
            sealed: Vec::new(),
            opts: Opts::default(),
            full: false,
            running: None,
            no_space_ok: false,
            flush_pages: 0,
            headroom_once: false,
            cleanup_keep: None,
            gets: Vec::new(),
            now: 0,
            frozen: BTreeSet::new(),
            logging: BTreeSet::new(),
            refuse: 0,
            rng: Cell::new(7),
            dropped: RefCell::default(),
            cleanup_upper: Vec::new(),
            quiet: None,
            resume: None,
            resumed: false,
        })
    }

    /// Writes one record and waits until it is durable (one batch per write): the write is acknowledged on `Ok`.
    pub fn write(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), Dead> {
        self.write_batch(&[(key, Op::of(value))])
    }

    /// Writes `ops` as one group-commit batch (several when they do not fit one, or the log asks for a flush in
    /// between) and waits until it is durable: acknowledged on `Ok`. The memtable takes a batch's entries once it is durable.
    pub fn write_batch(&mut self, ops: &[(&[u8], Op<'_>)]) -> Result<(), Dead> {
        let mut staged: Vec<(Vec<u8>, Option<Val>)> = Vec::new();
        let mut first = None;
        self.appended = 0;
        self.sealed.clear();
        for (key, op) in ops {
            let mut op = op.at(self.now);
            // The base is judged by the clock now: an expired one is absent, and a write over it is absolute (an
            // append relative to it would bring it back at replay).
            let stored = match staged.iter().rev().find(|e| e.0 == *key) {
                Some(e) => e.1.clone(),
                None => self.raw(key),
            };
            let base = stored.clone().filter(|v| !v.expired(self.now));
            match op {
                Op::Append(s) if stored.is_some() && base.is_none() => op = Op::Put(s),
                Op::Expire(_) if base.is_none() => {
                    self.appended += 1;
                    continue;
                }
                _ => {}
            }
            self.logging.insert(key.to_vec());
            let rec = record(key, op);
            loop {
                match self.wal.append(&rec) {
                    Ok(lsn) => {
                        first.get_or_insert(lsn);
                        self.appended += 1;
                        break;
                    }
                    Err(AppendError::NeedsFlush) => {
                        self.counts.needs_flush += 1;
                        self.commit_batch(&mut staged, &mut first)?;
                        self.flush()?;
                    }
                    Err(AppendError::BatchFull) => self.commit_batch(&mut staged, &mut first)?,
                    Err(e) => panic!("append: {e:?}"),
                }
            }
            staged.push((key.to_vec(), apply(base, op)));
        }
        self.commit_batch(&mut staged, &mut first)
    }

    /// Seals the records appended so far as one batch, writes it durably, then puts `staged` into the memtable.
    fn commit_batch(&mut self, staged: &mut Vec<(Vec<u8>, Option<Val>)>, first: &mut Option<u64>) -> Result<(), Dead> {
        if staged.is_empty() {
            return Ok(());
        }
        let sealed = loop {
            match self.wal.seal() {
                Ok(Some(s)) => break s,
                Err(SealError::NeedsFlush) => {
                    self.counts.needs_flush += 1;
                    self.flush()?;
                }
                other => panic!("seal: {other:?}"),
            }
        };
        self.sealed.push(self.appended);
        if sealed.runs().len() > 1 {
            self.counts.wraps += 1;
        }
        let l = self.engine.config().layout;
        let per = u64::from(wal::superblock::WAL_SECTOR) / BLOCK as u64;
        let (_, buf) = self.wal.in_flight().unwrap();
        for run in sealed.runs() {
            let bytes = &buf[run.first as usize * 4096..(run.first + run.sectors) as usize * 4096];
            self.disk.write(l.wal.start + run.slot * per, bytes)?;
        }
        self.disk.flush()?;
        self.wal.complete().unwrap();
        if self.mem_min == 0 {
            self.mem_min = first.take().unwrap();
        }
        *first = None;
        for (k, v) in staged.drain(..) {
            self.logging.remove(&k);
            self.mem.insert(k, v);
        }
        Ok(())
    }

    /// Freezes the memtable and flushes it into a table; the log releases its space up to the checkpoint.
    pub fn flush(&mut self) -> Result<FlushDone, Dead> {
        let frozen = std::mem::take(&mut self.mem);
        let min = std::mem::replace(&mut self.mem_min, 0);
        self.frozen = frozen.keys().cloned().collect();
        let entries: Vec<(&Vec<u8>, &Option<Val>)> = if self.step_sort {
            // The kernel's path: the frozen hash store's entries in any order, sorted in bounded steps.
            let mut items: Vec<(&Vec<u8>, &Option<Val>)> = frozen.iter().collect();
            items.reverse();
            let n = items.len();
            for i in 0..n / 2 {
                items.swap(i, (i * 7) % n.max(1));
            }
            let mut s = StepSort::new(items).unwrap();
            while !s.step(64, |a, b| a.0.cmp(b.0)) {}
            s.into_vec()
        } else {
            frozen.iter().collect()
        };
        let plan = self.plan(&entries, min);
        let r = self.flush_entries(plan, &entries);
        if r.is_err() {
            // Not flushed: the frozen memtable is still the data (a crash follows in these tests).
            self.mem = frozen;
            self.mem_min = min;
            self.frozen.clear();
        }
        r
    }

    /// The plan of a flush of `entries`, whose first record's LSN is `min` (0: none).
    fn plan(&mut self, entries: &[(&Vec<u8>, &Option<Val>)], min: u64) -> FlushPlan {
        let checkpoint = Checkpoint { position: self.wal.durable_position(), lsn: self.wal.durable_lsn() };
        let plan = FlushPlan {
            entries: entries.len() as u64,
            key_bytes: entries.iter().map(|e| e.0.len() as u64).sum(),
            value_bytes: entries.iter().map(|e| e.1.as_ref().map_or(0, |v| v.data.len() as u64)).sum(),
            expiring: entries.iter().filter(|e| e.1.as_ref().is_some_and(|v| v.expiry != 0)).count() as u64,
            min_lsn: if min == 0 { checkpoint.lsn } else { min },
            max_lsn: checkpoint.lsn,
            checkpoint,
        };
        self.flush_pages = self.flush_pages.max((plan.key_bytes + plan.value_bytes) / PAGE as u64 * 9 / 8 + 8);
        plan
    }

    /// Begins a flush of the memtable and holds it: its table id is taken now, its table is written and committed by
    /// [`flush_end`](Self::flush_end) (as a kernel flush that began before a compaction and commits after it). The
    /// held entries are in no memtable and no table meanwhile: no reads until then. Room is the test's to leave.
    pub fn flush_begin(&mut self) -> HeldFlush {
        let frozen = std::mem::take(&mut self.mem);
        let min = std::mem::replace(&mut self.mem_min, 0);
        self.frozen = frozen.keys().cloned().collect();
        let entries: Vec<(&Vec<u8>, &Option<Val>)> = frozen.iter().collect();
        let plan = self.plan(&entries, min);
        let f = self.engine.begin_flush(plan).expect("room for the held flush");
        HeldFlush { f, frozen }
    }

    /// Writes and commits a held flush's table.
    pub fn flush_end(&mut self, mut held: HeldFlush) -> Result<FlushDone, Dead> {
        let entries: Vec<(&Vec<u8>, &Option<Val>)> = held.frozen.iter().collect();
        let done = match self.build(&mut held.f, &entries) {
            Ok(Some(done)) => done,
            Ok(None) => panic!("no room for the held flush"),
            Err(e) => {
                held.f.abandon(&mut self.engine);
                return Err(e);
            }
        };
        self.frozen.clear();
        self.wal.release(done.checkpoint.position).unwrap();
        self.counts.flushes += 1;
        self.counts.tables += u64::from(done.table.is_some());
        Ok(done)
    }

    pub fn flush_entries(&mut self, plan: FlushPlan, entries: &[(&Vec<u8>, &Option<Val>)]) -> Result<FlushDone, Dead> {
        // The stall the kernel applies at `l0_stop`: no flush begins until compactions caught up (before the flush,
        // as the kernel does, so L0 never passes the stop; a stall checked after the flush let a power cut in its
        // compaction leave `l0_stop + 1` tables and the next op see them).
        if self.opts.compact
            && self.opts.interleave
            && self.engine.version().level(0).len() >= self.engine.level_config().l0_stop
        {
            self.finish_running()?;
            self.compact_all()?;
        }
        loop {
            let lc = *self.engine.level_config();
            if std::mem::take(&mut self.headroom_once) {
                self.engine.set_level_config(LevelConfig { headroom: false, ..lc });
                self.counts.headroom_flushes += 1;
            }
            let begun = self.engine.begin_flush(plan);
            self.engine.set_level_config(lc);
            let mut f = match begun {
                Ok(f) => f,
                Err(FlushError::NoSpace { .. }) => {
                    self.make_room()?;
                    continue;
                }
                Err(e) => panic!("begin_flush: {e:?} ({:?})", self.engine.level_sizes()),
            };
            match self.build(&mut f, entries) {
                Ok(Some(done)) => {
                    self.frozen.clear();
                    self.wal.release(done.checkpoint.position).unwrap();
                    self.counts.flushes += 1;
                    self.counts.tables += u64::from(done.table.is_some());
                    if self.opts.compact && !self.opts.interleave {
                        self.compact_all()?;
                    }
                    return Ok(done);
                }
                Ok(None) => {
                    // A restart found no larger extent: room first, then the flush again.
                    f.abandon(&mut self.engine);
                    self.make_room()?;
                }
                Err(e) => {
                    f.abandon(&mut self.engine);
                    return Err(e);
                }
            }
        }
    }

    /// A flush found no room: a forced compaction makes some (`Err(Dead)` with [`Db::full`] set when none can and
    /// [`Opts::allow_full`]; a panic otherwise).
    fn make_room(&mut self) -> Result<(), Dead> {
        if self.opts.compact && self.compact(true)?.is_some() {
            self.counts.forced += 1;
            return Ok(());
        }
        // The fallback the kernel takes: a cleanup, one bottom table at a time (when deletes make it worth it).
        if self.opts.compact && self.engine.cleanup_worth(self.now) && self.cleanup()?.is_some() {
            self.counts.forced += 1;
            return Ok(());
        }
        if self.opts.allow_full {
            let lc = self.engine.level_config();
            let reserve = self.engine.headroom(self.flush_pages);
            let free = self.engine.extents().free_pages();
            if self.opts.headroom_flush
                && lc.headroom
                && reserve > 0
                && free.saturating_sub(self.flush_pages) >= reserve / 2
            {
                self.headroom_once = true;
                return Ok(());
            }
            self.full = true;
            return Err(Dead);
        }
        panic!("no room for a flush and nothing to compact: {:?}", self.engine.level_sizes());
    }

    /// Adds the entries (again from the first after a restart into a larger extent), writes the table and commits
    /// it. `Ok(None)`: a restart found no room.
    fn build(&mut self, f: &mut Flush, entries: &[(&Vec<u8>, &Option<Val>)]) -> Result<Option<FlushDone>, Dead> {
        'build: loop {
            for (k, v) in entries {
                let value = lookup(v);
                loop {
                    let added = match f.add(k, value) {
                        Ok(()) => true,
                        Err(FlushError::Outgrown) => {
                            if !self.restart(f) {
                                return Ok(None);
                            }
                            continue 'build;
                        }
                        // A split flush ended a part: write it (the next part starts), then add the entry again.
                        Err(FlushError::Pending) => {
                            self.counts.cuts += 1;
                            false
                        }
                        // A split part's run cannot hold the entry: room first.
                        Err(FlushError::NoSpace { .. }) => return Ok(None),
                        Err(e) => panic!("add: {e:?}"),
                    };
                    while let Some(io) = f.io(&self.engine) {
                        match io {
                            Io::Write { lba, bytes } => self.disk.write(lba, bytes)?,
                            Io::Flush => unreachable!("a flush while building"),
                        }
                        match f.io_done(&mut self.engine) {
                            Ok(None) => {}
                            // No run for a split flush's next part.
                            Err(FlushError::NoSpace { .. }) => return Ok(None),
                            r => panic!("io_done while building: {r:?}"),
                        }
                    }
                    if added {
                        break;
                    }
                }
            }
            match f.finish(&mut self.engine) {
                Ok(()) => break,
                Err(FlushError::Outgrown) => {
                    if !self.restart(f) {
                        return Ok(None);
                    }
                }
                // An empty flush stages its commit in `finish`: a compaction's staged commit (`Busy`) or a full
                // manifest leaves it waiting, and `io_done` below retries it.
                Err(FlushError::Commit(CommitError::Busy | CommitError::Full)) => break,
                Err(e) => panic!("finish: {e:?}"),
            }
        }
        loop {
            match f.io(&self.engine) {
                Some(Io::Write { lba, bytes }) => self.disk.write(lba, bytes)?,
                Some(Io::Flush) => self.disk.flush()?,
                // Waiting for the manifest (`Busy`, `Full`): `io_done` retries the commit.
                None => {}
            }
            match f.io_done(&mut self.engine) {
                Ok(Some(done)) => return Ok(Some(done)),
                Ok(None) => {}
                // A compaction's commit is staged: it finishes first.
                Err(FlushError::Commit(CommitError::Busy)) => {
                    self.counts.commit_busy += 1;
                    assert!(self.running.is_some(), "manifest busy without a compaction");
                    self.finish_running()?;
                }
                // The manifest cannot take the table: a compaction removes some first.
                Err(FlushError::Commit(CommitError::Full)) if self.opts.compact => {
                    self.counts.manifest_full += 1;
                    assert!(self.compact(true)?.is_some(), "manifest full and nothing to compact");
                }
                Err(e) => panic!("io_done: {e:?}"),
            }
        }
    }

    /// Moves an outgrown flush to a larger extent; false if there is none.
    fn restart(&mut self, f: &mut Flush) -> bool {
        match f.restart(&mut self.engine) {
            Ok(()) => {
                self.counts.restarts += 1;
                true
            }
            Err(FlushError::NoSpace { .. }) => false,
            Err(e) => panic!("restart: {e:?}"),
        }
    }

    /// Drives `c` for up to `steps` steps (`None`: to its end).
    fn drive(&mut self, c: &mut Compaction, steps: Option<usize>) -> Result<Progress, Dead> {
        let budget = self.opts.budget.max(1);
        let mut buf = Vec::new();
        let mut n = 0;
        while steps.is_none_or(|s| n < s) {
            n += 1;
            let rule = Rule {
                now: self.now,
                mem: &self.mem,
                frozen: &self.frozen,
                logging: &self.logging,
                refuse: self.refuse,
                rng: &self.rng,
                dropped: &self.dropped,
            };
            match c.step(&mut self.engine, budget, &rule) {
                Ok(CompactStep::Read { lba, blocks }) => {
                    buf.resize(blocks as usize * BLOCK, 0);
                    self.disk.read(lba, &mut buf)?;
                    c.feed(&buf).expect("feed");
                }
                Ok(CompactStep::Io) => {
                    match c.io(&self.engine).expect("an I/O") {
                        Io::Write { lba, bytes } => self.disk.write(lba, bytes)?,
                        Io::Flush => self.disk.flush()?,
                    }
                    c.io_done(&mut self.engine).expect("io_done");
                }
                Ok(CompactStep::Yield) => {}
                Ok(CompactStep::Committed(d)) => {
                    assert!(d.cleanup.is_some(), "a step commit outside a cleanup");
                    self.counts.cleanup_steps += 1;
                    self.counts.expired += d.stats.expired;
                }
                Ok(CompactStep::Done(d)) => {
                    if d.cleanup.is_some_and(|c| c.dropped) {
                        self.counts.cleanups_done += 1;
                    }
                    if d.cleanup.is_some_and(|c| !c.merge) {
                        self.shadow_ended(d.out_level);
                    }
                    self.counts.compactions += 1;
                    self.counts.expired += d.stats.expired;
                    self.counts.into[d.out_level] += 1;
                    return Ok(Progress::Done(d));
                }
                // A removal took an input meanwhile.
                Err(CompactError::Stale) => return Ok(Progress::Stale),
                Err(CompactError::NoSpace { .. }) if self.no_space_ok => return Ok(Progress::NoSpace),
                Err(e) => panic!("compaction step: {e:?}"),
            }
        }
        Ok(Progress::Running)
    }

    /// Starts a compaction (`None`: nothing to do). No room: `None` (counted in `no_room`) unless `force` (a flush
    /// needs room: the headroom must keep a compaction possible), then a panic without [`Opts::allow_full`].
    fn begin(&mut self, force: bool) -> Option<Compaction> {
        let best = self.engine.pick_compaction(force);
        match self.engine.begin_compaction(force) {
            Ok(c) => {
                if let (Some(c), Some(best)) = (&c, best)
                    && !c.inputs().eq(best.inputs.iter().copied())
                {
                    self.counts.fallbacks += 1;
                }
                c
            }
            // Not needed now: it waits for room (flushes go on; a refused flush forces one).
            Err(CompactError::NoSpace { .. }) if !force || self.opts.allow_full => {
                self.counts.no_room += 1;
                None
            }
            Err(e) => panic!("begin_compaction: {e:?} ({:?})", self.engine.level_sizes()),
        }
    }

    /// Advances the running compaction by `steps` steps, starting one if none runs (and the picker wants one).
    pub fn step_running(&mut self, steps: usize) -> Result<(), Dead> {
        if self.running.is_none() {
            self.running = self.begin(false);
        }
        let Some(mut c) = self.running.take() else { return Ok(()) };
        // A cleanup is the fallback for want of room: it may find none either.
        self.no_space_ok = c.cleanup().is_some();
        let r = self.drive(&mut c, Some(steps));
        self.no_space_ok = false;
        match r {
            Ok(Progress::Running) => self.running = Some(c),
            // Only a cleanup gets here (`no_space_ok`).
            Ok(Progress::NoSpace) => {
                self.counts.cleanups_no_room += 1;
                self.abandon(c);
            }
            Ok(Progress::Done(_)) => c.abandon(&mut self.engine),
            Ok(Progress::Stale) => {
                self.counts.stale += 1;
                self.abandon(c);
            }
            Err(e) => {
                c.abandon(&mut self.engine);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Abandons `c` before its end, as the kernel does: a shadow-mode cleanup leaves its resume point with the
    /// tables above the bottom level as they are now (those flushed while it ran included).
    fn abandon(&mut self, c: Compaction) {
        if c.cleanup().is_some() {
            self.resume = c.cleanup_resume().and_then(|key| Some((self.upper()?, key)));
        }
        c.abandon(&mut self.engine);
    }

    /// Abandons the running compaction (if any) where it is; true if one ran. Not inside a write or a commit: it
    /// goes on until none is pending (the kernel stops one between them; giving up a staged commit poisons the
    /// manifest).
    pub fn abandon_running(&mut self) -> Result<bool, Dead> {
        while self.running.as_ref().is_some_and(|c| c.io(&self.engine).is_some()) {
            self.step_running(1)?;
        }
        let Some(c) = self.running.take() else { return Ok(false) };
        self.abandon(c);
        Ok(true)
    }

    /// The tables above the deepest level holding tables, and that level (`None`: no level below L0 holds tables).
    fn upper(&self) -> Option<Upper> {
        let v = self.engine.version();
        let bottom = v.bottom()?;
        Some((v.tables().iter().filter(|t| usize::from(t.meta().level) < bottom).map(|t| t.id()).collect(), bottom))
    }

    /// Runs the running compaction (if any) to its end.
    pub fn finish_running(&mut self) -> Result<(), Dead> {
        while self.running.is_some() {
            self.step_running(usize::MAX)?;
        }
        Ok(())
    }

    /// Runs one compaction to its end (`None`: nothing to do), after the running one. A power cut abandons it.
    pub fn compact(&mut self, force: bool) -> Result<Option<CompactDone>, Dead> {
        self.finish_running()?;
        let Some(mut c) = self.begin(force) else { return Ok(None) };
        let r = self.drive_until_room(&mut c);
        c.abandon(&mut self.engine);
        match r? {
            Some(Progress::Done(d)) => Ok(Some(d)),
            None => Ok(None),
            Some(p) => panic!("a compaction alone ended {p:?}"),
        }
    }

    /// The `keep` that makes a cleanup take the shadow mode (just less free than the merge mode wants) while its
    /// outputs still have room for a bottom table's worth; `None` if there is no such room.
    pub fn shadow_keep(&self) -> Option<u64> {
        let v = self.engine.version();
        let bottom = (1..lsm::LEVELS).rev().find(|&l| !v.level(l).is_empty())?;
        let upper: u64 =
            v.tables().iter().filter(|t| usize::from(t.meta().level) < bottom).map(|t| t.extent().pages).sum();
        let largest = v.level(bottom).iter().map(|t| t.extent().pages).max()?;
        let lc = self.engine.level_config();
        let free = self.engine.extents().free_pages();
        let keep = free.checked_sub(lc.room_for(upper + largest))? + 1;
        (free - keep >= lc.room_for(largest)).then_some(keep)
    }

    /// Starts a cleanup (after the running compaction; `None`: it does not apply). It runs alongside other ops,
    /// advanced by [`step_running`](Self::step_running). As in the kernel, it resumes a shadow-mode one abandoned
    /// partway ([`abandon_running`](Self::abandon_running), or out of room) if the tables above the bottom level and
    /// that level are what they were at the abandon.
    pub fn begin_cleanup(&mut self) -> Result<bool, Dead> {
        self.finish_running()?;
        let upper = self.upper();
        let after = self.resume.take().filter(|(u, _)| Some(u) == upper.as_ref()).map(|(_, key)| key);
        let (above, bottom) = upper.unwrap_or_default();
        self.resumed = after.is_some();
        // The tables that came in since the pass first began: in the resumed pass's snapshot, never to be flagged.
        let later = above.iter().any(|id| !self.cleanup_upper.contains(id));
        if after.is_none() {
            self.cleanup_upper = above.clone();
        }
        match self.engine.begin_cleanup(self.cleanup_keep.unwrap_or(self.flush_pages), after.as_deref()) {
            Ok(Some(c)) => {
                self.counts.cleanups += 1;
                if after.is_some() {
                    assert!(!c.cleanup().is_some_and(|p| p.merge), "a resumed cleanup in the merge mode");
                    self.counts.resumes += 1;
                    self.counts.resumes_with_later += u64::from(later);
                }
                self.running = Some(c);
                Ok(true)
            }
            // A resumed pass that finds nothing left to do: that is its end.
            Ok(None) if after.is_some() && !above.is_empty() => {
                self.shadow_ended(bottom);
                Ok(false)
            }
            Ok(None) => Ok(false),
            // No room to finish one: as full as it gets.
            Err(CompactError::NoSpace { .. }) => {
                self.counts.no_room += 1;
                Ok(false)
            }
            Err(e) => panic!("begin_cleanup: {e:?} ({:?})", self.engine.level_sizes()),
        }
    }

    /// Runs a cleanup to its end (`None`: it does not apply), after the running compaction. A power cut abandons it.
    /// Out of room mid-way: `None` with [`Opts::allow_full`] (counted in `no_room`), else a panic.
    pub fn cleanup(&mut self) -> Result<Option<CompactDone>, Dead> {
        if !self.begin_cleanup()? {
            return Ok(None);
        }
        let Some(mut c) = self.running.take() else { unreachable!() };
        let r = self.drive_until_room(&mut c);
        match r {
            Ok(Some(Progress::Done(d))) => {
                c.abandon(&mut self.engine);
                Ok(Some(d))
            }
            // Out of room: abandoned where it stopped.
            Ok(None) => {
                self.abandon(c);
                Ok(None)
            }
            Ok(Some(p)) => panic!("a cleanup alone ended {p:?}"),
            Err(e) => {
                c.abandon(&mut self.engine);
                Err(e)
            }
        }
    }

    /// A shadow-mode cleanup into `out_level` just ran to its end (`compact` module docs, "Baseline"), checked
    /// against what the harness knows: the tables above the bottom level when the pass began from its first range
    /// are flagged and no others (not those that came in before a resume either: the ranges done by then never ran
    /// against them), so the new deletes are exactly those of the tables that came in meanwhile, at any time; if
    /// the pass emptied its bottom level, nothing is flagged.
    fn shadow_ended(&mut self, out_level: usize) {
        self.counts.shadow_ends += 1;
        self.counts.resumed_ends += u64::from(self.resumed);
        let v = self.engine.version();
        let (baseline, credit) = self.engine.cleanup_baseline();
        assert_eq!(self.engine.cleanup_moved(), 0, "entries count as moved right after a shadow-mode end");
        if v.bottom() != Some(out_level) {
            assert_eq!((baseline, credit), (None, 0), "a baseline over a bottom level that is gone");
            assert!(v.tables().iter().all(|t| !t.is_cleaned()), "a flag without a baseline");
            return;
        }
        self.counts.baselines += 1;
        assert_eq!((baseline, credit), (Some(out_level), 0), "a shadow-mode end set no baseline");
        let (mut later, mut tables) = (0, 0);
        for t in v.tables().iter().filter(|t| usize::from(t.meta().level) < out_level) {
            let ran = self.cleanup_upper.contains(&t.id());
            assert_eq!(t.is_cleaned(), ran, "table {} (there when the pass first began: {ran})", t.id());
            if !ran {
                later += t.meta().tombstones + t.meta().expiring;
                tables += 1;
            }
        }
        self.counts.resumed_ends_with_later += u64::from(self.resumed && tables > 0);
        assert_eq!(self.engine.cleanup_new(u64::MAX).0, later, "the new deletes right after a shadow-mode end");
        if later == 0 {
            self.quiet = Some(v.tables().iter().map(|t| t.id()).collect());
        }
    }

    /// What the engine keeps about cleanups (`compact` module docs, "Baseline"), after any op:
    /// - no over-count: while the tables are those a shadow-mode cleanup left with nothing to count, no delete is
    ///   new, now or at any later time (their entries may expire: the pass already ran against them);
    /// - no under-count: the keys of the baseline's bottom level that a flagged table also holds are at most the
    ///   entries compactions moved into that level since the flags were set (a flag says the bottom copies its
    ///   table shadowed are gone; what came in under it later counts again, up to that number): none while nothing
    ///   moved;
    /// - flags only above the baseline's level, which is the deepest one holding tables; none, no credit and
    ///   nothing moved without a baseline; a credit of at most the unflagged tombstones.
    pub fn check_baseline(&mut self) {
        let v = self.engine.version();
        let (baseline, credit) = self.engine.cleanup_baseline();
        let ids: Vec<u64> = v.tables().iter().map(|t| t.id()).collect();
        if self.quiet.as_ref() == Some(&ids) {
            for now in [0, self.now, self.now + 1000, u64::MAX] {
                assert_eq!(self.engine.cleanup_new(now).0, 0, "deletes a cleanup ran against count as new at {now}");
            }
            assert!(!self.engine.cleanup_worth(u64::MAX));
            self.counts.quiet_checks += 1;
        } else {
            self.quiet = None;
        }
        let flagged: Vec<usize> = (0..ids.len()).filter(|&t| v.tables()[t].is_cleaned()).collect();
        let moved = self.engine.cleanup_moved();
        let Some(bottom) = baseline else {
            assert!(flagged.is_empty(), "tables {flagged:?} are flagged without a baseline");
            assert_eq!((credit, moved), (0, 0), "a credit or moved entries without a baseline");
            return;
        };
        assert_eq!(v.bottom(), Some(bottom), "the baseline is not the deepest level holding tables");
        let level = |t: usize| usize::from(v.tables()[t].meta().level);
        assert!(flagged.iter().all(|&t| level(t) < bottom), "a flagged table at or below the baseline's level");
        let unflagged: u64 = (0..ids.len())
            .filter(|&t| level(t) < bottom && !flagged.contains(&t))
            .map(|t| v.tables()[t].meta().tombstones)
            .sum();
        assert!(credit <= unflagged, "a credit of {credit} for {unflagged} unflagged tombstones");
        if flagged.is_empty() {
            return;
        }
        let entries = self.table_entries();
        let at_bottom: BTreeSet<&[u8]> =
            entries.iter().filter(|e| usize::from(e.1) == bottom).map(|e| e.2.as_slice()).collect();
        let under: BTreeSet<&[u8]> = entries
            .iter()
            .filter(|e| flagged.contains(&e.0) && at_bottom.contains(e.2.as_slice()))
            .map(|e| e.2.as_slice())
            .collect();
        assert!(
            under.len() as u64 <= moved,
            "flagged tables hold {} keys the bottom level still has, with {moved} entries moved under them: {:?}",
            under.len(),
            under.iter().take(4).map(|k| String::from_utf8_lossy(&k[..k.len().min(40)])).collect::<Vec<_>>()
        );
        self.counts.flag_checks += 1;
        self.counts.moved_checks += u64::from(moved > 0);
        self.counts.moved_hits += u64::from(!under.is_empty());
    }

    /// [`drive`](Self::drive) to the end; `None` if an output found no room and [`Opts::allow_full`] is set.
    fn drive_until_room(&mut self, c: &mut Compaction) -> Result<Option<Progress>, Dead> {
        self.no_space_ok = self.opts.allow_full;
        let r = self.drive(c, None);
        self.no_space_ok = false;
        match r {
            Ok(Progress::NoSpace) => {
                self.counts.no_room += 1;
                Ok(None)
            }
            r => r.map(Some),
        }
    }

    /// Compacts until the picker has nothing to do; returns how many ran.
    pub fn compact_all(&mut self) -> Result<u64, Dead> {
        let mut n = 0;
        while self.compact(false)?.is_some() {
            n += 1;
            assert!(n < 1000, "compactions do not converge: {:?}", self.engine.level_sizes());
        }
        Ok(n)
    }

    /// Removes the tables `ids` from the manifest (and so their data). A running compaction whose commit is staged
    /// finishes first; one that is not goes stale at its commit.
    pub fn remove(&mut self, ids: &[u64]) -> Result<(), Dead> {
        let mut c = loop {
            match self.engine.begin_remove(ids) {
                Ok(c) => break c,
                Err(CommitError::Busy) if self.running.is_some() => self.finish_running()?,
                Err(e) => panic!("begin_remove: {e:?}"),
            }
        };
        loop {
            match c.io(&self.engine).expect("an I/O") {
                Io::Write { lba, bytes } => {
                    if let Err(e) = self.disk.write(lba, bytes) {
                        c.abandon(&mut self.engine);
                        return Err(e);
                    }
                }
                Io::Flush => {
                    if let Err(e) = self.disk.flush() {
                        c.abandon(&mut self.engine);
                        return Err(e);
                    }
                }
            }
            if c.io_done(&mut self.engine) {
                return Ok(());
            }
        }
    }

    /// Starts a read of `key` from the tables that stays open across later ops (it keeps its `Version`); `want` is
    /// what it must find (the tables' answer now).
    pub fn open_get(&mut self, key: &[u8]) {
        let want = self.get_tables(key);
        let key: &'static [u8] = Box::leak(key.to_vec().into_boxed_slice());
        let get = self.engine.get(key);
        self.gets.push(OpenGet { key, want, get });
    }

    /// Finishes every open read: each finds what the tables held when it began.
    pub fn finish_gets(&mut self) {
        let mut buf = Vec::new();
        for mut g in std::mem::take(&mut self.gets) {
            let got = loop {
                match g.get.step() {
                    GetStep::Absent => break None,
                    GetStep::Read { lba, blocks } => {
                        buf.resize(blocks as usize * BLOCK, 0);
                        self.disk.read(lba, &mut buf).unwrap();
                        if let Some(f) = g.get.feed(&buf).expect("feed") {
                            break Some(found(f));
                        }
                    }
                }
            };
            assert_eq!(got, g.want, "an open read of {:?}", String::from_utf8_lossy(&g.key[..g.key.len().min(40)]));
        }
        self.engine.reclaim();
    }

    /// The tables' answer for `key` (no memtable).
    pub fn get_tables(&mut self, key: &[u8]) -> Option<Option<Val>> {
        if self.opts.cache > 0 {
            return self.get_cached(key);
        }
        let mut g = self.engine.get(key);
        let mut buf = Vec::new();
        loop {
            match g.step() {
                GetStep::Absent => return None,
                GetStep::Read { lba, blocks } => {
                    buf.resize(blocks as usize * BLOCK, 0);
                    self.disk.read(lba, &mut buf).unwrap();
                    if let Some(f) = g.feed(&buf).expect("feed") {
                        return Some(found(f));
                    }
                }
            }
        }
    }

    /// The tables' answer for `key` through the engine's block cache.
    pub fn get_cached(&mut self, key: &[u8]) -> Option<Option<Val>> {
        let mut g = self.engine.get(key);
        let mut buf = Vec::new();
        loop {
            match g.step_cached(self.engine.cache()).expect("step_cached") {
                CachedStep::Absent => return None,
                CachedStep::Found(f) => return Some(found(f)),
                CachedStep::Read { lba, blocks } => {
                    buf.resize(blocks as usize * BLOCK, 0);
                    self.disk.read(lba, &mut buf).unwrap();
                    if let Some(f) = g.feed_cached(self.engine.cache_mut(), &buf).expect("feed") {
                        return Some(found(f));
                    }
                }
            }
        }
    }

    /// Every table's entries in read order: `(table index, level, key, value)`.
    pub fn table_entries(&mut self) -> Vec<TableEntry> {
        let v = self.engine.version();
        let mut out = Vec::new();
        let mut buf = Vec::new();
        for t in 0..v.tables().len() {
            let level = v.tables()[t].meta().level;
            for b in 0..v.blocks(t) {
                let (lba, blocks) = v.block_read(t, b).unwrap();
                buf.resize(blocks as usize * BLOCK, 0);
                self.disk.read(lba, &mut buf).unwrap();
                v.for_each_entry(t, b, &buf, |k, val| {
                    let val = match val {
                        Lookup::Value { data, expiry } => Some(Val { data: data.to_vec(), expiry }),
                        Lookup::Deleted => None,
                    };
                    out.push((t, level, k.to_vec(), val));
                })
                .unwrap();
            }
        }
        out
    }

    /// A full merge scan: the memtable over the tables, newest first (the first table in read order that has a key
    /// decides); the live keys and values (expired ones left out).
    pub fn scan(&mut self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let mut seen = self.mem.clone();
        for (_, _, k, v) in self.table_entries() {
            seen.entry(k).or_insert(v);
        }
        let now = self.now;
        seen.into_iter().filter_map(|(k, v)| v.filter(|v| !v.expired(now)).map(|v| (k, v.data))).collect()
    }

    /// Levels below L0 hold tables apart and sorted by key (their actual first and last keys), and every table's
    /// bounds cover its keys.
    pub fn check_levels(&mut self) {
        let v = self.engine.version();
        let entries = self.table_entries();
        let mut range: Vec<Option<(Vec<u8>, Vec<u8>)>> = vec![None; v.tables().len()];
        for (t, _, k, _) in &entries {
            let r = range[*t].get_or_insert_with(|| (k.clone(), k.clone()));
            assert!(k >= &r.1, "keys out of order in table {t}");
            r.1 = k.clone();
            assert!(v.tables()[*t].meta().may_hold(k), "table {t}'s bounds miss a key");
        }
        // Tables whose bounds are cut to the same bytes may lie in any order in the version: sort by actual keys.
        for l in 1..lsm::LEVELS {
            let mut ranges: Vec<(&Vec<u8>, &Vec<u8>, u64)> = (0..v.tables().len())
                .filter(|&t| usize::from(v.tables()[t].meta().level) == l)
                .map(|t| {
                    let r = range[t].as_ref().expect("an empty table");
                    (&r.0, &r.1, v.tables()[t].id())
                })
                .collect();
            ranges.sort();
            for w in ranges.windows(2) {
                assert!(w[0].1 < w[1].0, "level {l}: tables {} and {} overlap", w[0].2, w[1].2);
            }
        }
    }

    /// The value of `key` (`None` once it expired): memtable, then tables.
    pub fn get(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let now = self.now;
        self.raw(key).filter(|v| !v.expired(now)).map(|v| v.data)
    }

    /// The value of `key` as stored, expired or not.
    pub fn raw(&mut self, key: &[u8]) -> Option<Val> {
        if let Some(v) = self.mem.get(key) {
            return v.clone();
        }
        self.get_tables(key).flatten()
    }

    /// Goes on where `db` was, after a crash: its clock, and what its compactions' rule did.
    pub fn inherit(&mut self, db: &Db) {
        self.now = db.now;
        self.refuse = db.refuse;
        self.rng.set(db.rng.get());
        self.dropped = db.dropped.clone();
    }

    /// The allocator agrees with the live tables, the removed ones reads still hold and the running compaction's
    /// outputs: no two overlap, none is free, and their pages plus the free pages are the area.
    pub fn check_extents(&self) {
        let v = self.engine.version();
        let running = self.running.iter().flat_map(|c| c.extents().iter().copied());
        let mut ext: Vec<_> =
            v.tables().iter().map(|t| t.extent()).chain(self.engine.reclaiming()).chain(running).collect();
        ext.sort();
        for w in ext.windows(2) {
            assert!(w[0].end() <= w[1].page, "live extents overlap: {:?}", w);
        }
        let e = self.engine.extents();
        let live: u64 = ext.iter().map(|x| x.pages).sum();
        assert_eq!(live + e.free_pages(), e.total(), "pages leaked or doubly used");
        for f in e.free_runs() {
            assert!(ext.iter().all(|x| !x.overlaps(&f)), "free run {f:?} overlaps a live or held table");
        }
        assert_eq!(v.tables().len(), self.engine.manifest().state().tables().len());
    }
}

/// An owned [`Op`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnedOp {
    Put(Vec<u8>),
    Delete,
    Append(Vec<u8>),
    PutEx(Vec<u8>, u64),
    Expire(u64),
}

impl OwnedOp {
    pub fn of(op: Op<'_>) -> Self {
        match op {
            Op::Put(v) => OwnedOp::Put(v.to_vec()),
            Op::Delete => OwnedOp::Delete,
            Op::Append(s) => OwnedOp::Append(s.to_vec()),
            Op::PutEx(v, e) => OwnedOp::PutEx(v.to_vec(), e),
            Op::Expire(e) => OwnedOp::Expire(e),
        }
    }

    pub fn as_op(&self) -> Op<'_> {
        match self {
            OwnedOp::Put(v) => Op::Put(v),
            OwnedOp::Delete => Op::Delete,
            OwnedOp::Append(s) => Op::Append(s),
            OwnedOp::PutEx(v, e) => Op::PutEx(v, *e),
            OwnedOp::Expire(e) => Op::Expire(*e),
        }
    }
}

/// The acknowledged state, and the writes in flight at a crash.
#[derive(Clone, Debug, Default)]
pub struct Model {
    /// The live keys' values: what every read must answer.
    pub acked: BTreeMap<Vec<u8>, Vec<u8>>,
    /// Of those, the expiries (keys without one are not here).
    pub ttl: BTreeMap<Vec<u8>, u64>,
    /// Keys whose last value expired, and that value: it reads as absent, and stays stored until the rule lets it go.
    pub dead: BTreeMap<Vec<u8>, Val>,
    /// The ops of the write in flight, in order.
    pub pending: Vec<(Vec<u8>, OwnedOp)>,
    /// Prefixes of `pending` (op counts) that may be durable: the ends of the batches the write sealed.
    pub sealed: Vec<usize>,
    /// Every key ever written.
    pub keys: BTreeSet<Vec<u8>>,
}

impl Model {
    /// Writes through `db`, keeping the model.
    pub fn write(&mut self, db: &mut Db, key: &[u8], value: Option<&[u8]>) -> Result<(), Dead> {
        self.write_batch(db, &[(key, Op::of(value))])
    }

    /// Writes `ops` as one group commit through `db`, keeping the model.
    pub fn write_batch(&mut self, db: &mut Db, ops: &[(&[u8], Op<'_>)]) -> Result<(), Dead> {
        self.pending = ops.iter().map(|(k, op)| (k.to_vec(), OwnedOp::of(op.at(db.now)))).collect();
        for (k, _) in ops {
            self.keys.insert(k.to_vec());
        }
        let r = db.write_batch(ops);
        self.sealed = db.sealed.clone();
        r?;
        // Acknowledged: applied in place (no copy of the whole map per write).
        for (k, op) in std::mem::take(&mut self.pending) {
            self.apply(db, k, op.as_op());
        }
        Ok(())
    }

    /// Applies one op that is durable.
    fn apply(&mut self, db: &Db, k: Vec<u8>, op: Op<'_>) {
        let base = self.acked.remove(&k).map(|data| Val { data, expiry: self.ttl.remove(&k).unwrap_or(0) });
        if matches!(op, Op::Expire(_)) && base.is_none() {
            return;
        }
        // The new value or tombstone hides an expired one from now on.
        self.dead.remove(&k);
        db.dropped.borrow_mut().remove(&k);
        if let Some(v) = apply(base, op) {
            if v.expiry != 0 {
                self.ttl.insert(k.clone(), v.expiry);
            }
            self.acked.insert(k, v.data);
        }
    }

    /// Moves the clock on to `now`: keys whose expiry it reaches read as absent.
    pub fn advance(&mut self, db: &mut Db, now: u64) {
        assert!(now >= db.now, "the clock never goes back");
        db.now = now;
        let gone: Vec<Vec<u8>> = self.ttl.iter().filter(|e| *e.1 <= now).map(|e| e.0.clone()).collect();
        for k in gone {
            let expiry = self.ttl.remove(&k).unwrap();
            if let Some(data) = self.acked.remove(&k) {
                self.dead.insert(k, Val { data, expiry });
            }
        }
    }

    /// Forgets every key (FLUSHALL).
    pub fn clear(&mut self) {
        self.acked.clear();
        self.ttl.clear();
        self.dead.clear();
        self.pending.clear();
    }

    /// What is stored for every key ever written is its last value and expiry; for an expired one nothing if (and
    /// only if) the rule let it go; for a deleted one nothing. So nothing live or refused is lost, and no older copy
    /// comes back, not even an expired one.
    pub fn check_raw(&self, db: &mut Db) {
        if let Err(e) = self.raw_differs(db) {
            panic!("{e}");
        }
    }

    fn raw_differs(&self, db: &mut Db) -> Result<(), String> {
        for k in &self.keys {
            let got = db.raw(k);
            let let_go = db.dropped.borrow().contains(k);
            let live = self.acked.get(k).map(|v| (v, self.ttl.get(k).copied().unwrap_or(0)));
            let (ok, what) = match (live, self.dead.get(k)) {
                (Some((v, e)), _) => {
                    (got.as_ref().is_some_and(|g| g.data == *v && g.expiry == e), "a live value or its expiry differs")
                }
                (None, Some(v)) => {
                    (got.as_ref() == Some(v) || (got.is_none() && let_go), "an expired value was lost or replaced")
                }
                (None, None) => (got.is_none(), "an old copy came back"),
            };
            if !ok {
                return Err(format!(
                    "{:?} at {}: {what} (stored {:?}, let go: {let_go})",
                    String::from_utf8_lossy(&k[..k.len().min(40)]),
                    db.now,
                    got.map(|v| (v.data.len(), v.expiry))
                ));
            }
        }
        Ok(())
    }

    /// After a recovery: every key reads as acknowledged, or the write in flight landed up to the end of one of its
    /// batches (all of a batch's records or none). The model then takes what landed.
    pub fn verify(&mut self, db: &mut Db) {
        let got: BTreeMap<Vec<u8>, (Vec<u8>, u64)> = self
            .keys
            .clone()
            .into_iter()
            .filter_map(|k| db.raw(&k).filter(|v| !v.expired(db.now)).map(|v| (k, (v.data, v.expiry))))
            .collect();
        let pending = std::mem::take(&mut self.pending);
        let mut ends = vec![0];
        ends.extend(self.sealed.iter().copied().filter(|&n| n <= pending.len()));
        for n in ends {
            let mut want = self.clone();
            // The keys the rule let go stay noted until the state is known to be this one.
            let noted = db.dropped.borrow().clone();
            for (k, op) in &pending[..n] {
                want.apply(db, k.clone(), op.as_op());
            }
            let same = got.len() == want.acked.len()
                && want.acked.iter().all(|(k, v)| {
                    got.get(k).is_some_and(|g| g.0 == *v && g.1 == want.ttl.get(k).copied().unwrap_or(0))
                });
            // Two prefixes may read alike and differ in what is stored (a delete of an expired key).
            if same && want.raw_differs(db).is_ok() {
                *self = want;
                return;
            }
            *db.dropped.borrow_mut() = noted;
        }
        let diff: Vec<String> = self
            .keys
            .iter()
            .filter(|k| got.get(*k).map(|g| &g.0) != self.acked.get(*k))
            .map(|k| {
                format!(
                    "{:?}: got {:?}, acked {:?}",
                    String::from_utf8_lossy(&k[..k.len().min(40)]),
                    got.get(k).map(|g| g.0.len()),
                    self.acked.get(k).map(Vec::len)
                )
            })
            .collect();
        panic!(
            "no batch prefix matches (pending {} ops, sealed at {:?}): {diff:?}; {:?}",
            pending.len(),
            self.sealed,
            self.raw_differs(db)
        );
    }
}

/// A value for key number `k`, version `ver`, of `len` bytes (checkable content).
pub fn value(k: u64, ver: u64, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut x = k.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ ver;
    while v.len() < len {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

pub fn key(k: u64) -> Vec<u8> {
    format!("key{k:05}").into_bytes()
}
