//! The per-core engine state: configuration, manifest, extents, the table list, and manifest commits that remove
//! tables.

use alloc::{rc::Rc, vec::Vec};

use crc32c::Crc32c;
use wal::superblock::{Layout, Region, Superblock};

use crate::{
    BlockCache, Checkpoint, Edit, Extents, Get, Io, LevelConfig, LevelSizes, Manifest, PAGE,
    manifest::CommitError,
    table::{OpenTable, Version},
};

/// What an engine needs to know about its range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Where the manifest, log and table area lie.
    pub layout: Layout,
    /// The superblock's log id: the manifest derives its halves' ids from it.
    pub log_id: u32,
    pub crc: Crc32c,
    /// Seed of the tables' bloom filter hash.
    pub hash_seed: u64,
    /// Bloom filter bits per key and data block restart interval of the tables a flush writes.
    pub bits_per_key: u8,
    pub restart_interval: u16,
}

/// Why a [`Config`] was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The block size is not a power of two in `512..=4096`.
    BlockSize,
    /// A region is empty, not whole pages, or overlaps another; the text names it.
    Region(&'static str),
    /// The bloom filter or restart options are out of range.
    TableOptions,
}

impl Config {
    /// The configuration a superblock describes, with the default table options.
    pub fn from_superblock(sb: &Superblock, crc: Crc32c) -> Config {
        Config {
            layout: sb.layout(),
            log_id: sb.log_id,
            crc,
            hash_seed: sb.seed,
            bits_per_key: sstable::DEFAULT_BITS_PER_KEY,
            restart_interval: sstable::DEFAULT_RESTART_INTERVAL,
        }
    }

    /// Checks the layout: regions of whole pages, disjoint; a manifest of two halves of at most 1 GiB each; a table
    /// area of at least [`MIN_TABLE_PAGES`](crate::MIN_TABLE_PAGES).
    pub fn check(&self) -> Result<(), ConfigError> {
        let l = &self.layout;
        let bs = l.block_size;
        if !bs.is_power_of_two() || !(512..=PAGE as u32).contains(&bs) {
            return Err(ConfigError::BlockSize);
        }
        let bpp = l.blocks_per_page();
        let whole = |r: Region| {
            r.blocks > 0
                && r.start.is_multiple_of(bpp)
                && r.blocks.is_multiple_of(bpp)
                && r.start.checked_add(r.blocks).is_some()
        };
        if !whole(l.manifest) || !whole(l.wal) || !whole(l.tables) {
            return Err(ConfigError::Region("a region is empty or not whole pages"));
        }
        let half = l.manifest_pages() / 2;
        if l.manifest_pages() % 2 != 0 || half == 0 || half > (1 << 18) {
            return Err(ConfigError::Region("the manifest is not two halves of 1 to 2^18 pages"));
        }
        if l.table_pages() < crate::MIN_TABLE_PAGES {
            return Err(ConfigError::Region("the table area is too small"));
        }
        let apart = |a: Region, b: Region| a.end() <= b.start || b.end() <= a.start;
        if !apart(l.manifest, l.wal) || !apart(l.manifest, l.tables) || !apart(l.wal, l.tables) {
            return Err(ConfigError::Region("regions overlap"));
        }
        if self.bits_per_key == 0 || self.bits_per_key > sstable::MAX_BITS_PER_KEY || self.restart_interval == 0 {
            return Err(ConfigError::TableOptions);
        }
        Ok(())
    }
}

/// One core's LSM engine without its memtable and log writer (crate docs): the manifest, the extents, the table
/// list. Every operation that writes is a step machine handing out [`Io`]; one runs at a time.
#[derive(Debug)]
pub struct Engine {
    pub(crate) cfg: Config,
    pub(crate) manifest: Manifest,
    pub(crate) extents: Extents,
    pub(crate) version: Rc<Version>,
    /// Tables a durable commit removed whose extents a [`Get`] may still read: freed once nothing else holds them.
    pub(crate) reclaim: Vec<Rc<OpenTable>>,
    /// A flush or commit is running.
    pub(crate) busy: bool,
    /// The next table id to hand out (at least the manifest's: ids of abandoned flushes are not reused in memory).
    pub(crate) next_id: u64,
    /// The compaction policy's sizes.
    pub(crate) levels: LevelConfig,
    /// A compaction is running (it runs alongside a flush; only one of each).
    pub(crate) compacting: bool,
    /// Per level, the bounds and id of the last table compacted out of it: the next is the first table after it in
    /// the level's order (round-robin; tables whose cut bounds tie are told apart by id). One slot per level, reserved
    /// at the first compaction (empty before: a `Vec` keeps the engine small, it is moved by value at boot).
    pub(crate) compact_ptr: Vec<Option<crate::TableMeta>>,
    /// Decoded data blocks for reads ([`Get::step_cached`]); disabled until [`set_cache`](Self::set_cache).
    pub(crate) cache: BlockCache,
    /// The bottom level the tables' `cleaned` flags refer to (`compact` module docs, "Baseline"): the deepest level
    /// holding tables whenever it is set. `None`: no table of the version is flagged.
    pub(crate) baseline: Option<usize>,
    /// Tombstones in unflagged tables above the bottom level that a shadow-mode cleanup already ran against (they
    /// came out of flagged tables in a compaction that also took unflagged ones); 0 without a baseline.
    pub(crate) credit: u64,
    /// Entries that compactions of picks moved from above into the baseline's bottom level since the flags were set
    /// (they lie under the flagged tables, whose deletes never ran against them: the bound of what the baseline
    /// hides); 0 without a baseline.
    pub(crate) moved: u64,
}

impl Engine {
    /// The engine of a freshly formatted range: no tables, checkpoint at the log's start, no manifest half written
    /// yet (the first commit writes generation 1 into half 0).
    pub fn format(cfg: Config) -> Result<Engine, ConfigError> {
        Self::from_parts(cfg, crate::State::default(), None, Vec::new(), 0)
    }

    pub(crate) fn from_parts(
        cfg: Config,
        state: crate::State,
        current: Option<(usize, wal::Resume)>,
        tables: Vec<Rc<OpenTable>>,
        claimed_generation: u64,
    ) -> Result<Engine, ConfigError> {
        cfg.check()?;
        let l = cfg.layout;
        let mut extents = Extents::new(l.table_pages());
        for t in &tables {
            extents.reserve(t.extent()).map_err(|_| ConfigError::Region("tables overlap"))?;
        }
        let next_id = state.next_table_id;
        let manifest =
            Manifest::new(&cfg, state, current, claimed_generation).map_err(|_| ConfigError::Region("manifest"))?;
        let version = Version::new(cfg.crc, l.tables.start, l.blocks_per_page(), tables);
        Ok(Engine {
            cfg,
            manifest,
            extents,
            version: Rc::new(version),
            reclaim: Vec::new(),
            busy: false,
            next_id,
            levels: LevelConfig::for_area(l.table_pages()),
            compacting: false,
            compact_ptr: Vec::new(),
            cache: BlockCache::disabled(),
            // In memory only: after a restart every delete counts as new.
            baseline: None,
            credit: 0,
            moved: 0,
        })
    }

    /// The compaction policy's sizes ([`LevelConfig::for_area`] of the table area unless set).
    pub fn level_config(&self) -> &LevelConfig {
        &self.levels
    }

    /// Replaces the compaction policy's sizes (tests; a tuned kernel).
    pub fn set_level_config(&mut self, levels: LevelConfig) {
        self.levels = levels;
    }

    /// Pages, tables and targets per level of the current version.
    pub fn level_sizes(&self) -> LevelSizes {
        LevelSizes::of(&self.levels, &self.version)
    }

    /// Pages the compaction headroom keeps free when a flush adds a table of `flush_pages` pages (0 with the headroom
    /// off; `levels` module docs, "Headroom"): what a flush may not take.
    pub fn headroom(&self, flush_pages: u64) -> u64 {
        crate::levels::reserve(&self.levels, &self.version, self.cfg.layout.table_pages(), flush_pages)
    }

    /// The block cache reads may use.
    pub fn cache(&self) -> &BlockCache {
        &self.cache
    }

    pub fn cache_mut(&mut self) -> &mut BlockCache {
        &mut self.cache
    }

    /// Installs a block cache (replacing the current one and its blocks).
    pub fn set_cache(&mut self, cache: BlockCache) {
        self.cache = cache;
    }

    /// Whether a compaction is running.
    pub fn is_compacting(&self) -> bool {
        self.compacting
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The table list reads use now.
    pub fn version(&self) -> Rc<Version> {
        self.version.clone()
    }

    /// A lookup of `key` in the tables (the caller looked in its memtables first).
    pub fn get<'k>(&self, key: &'k [u8]) -> Get<'k> {
        Get::new(self.version.clone(), key)
    }

    /// The durable checkpoint: recovery replays the log from here.
    pub fn checkpoint(&self) -> Checkpoint {
        self.manifest.state().checkpoint
    }

    pub fn extents(&self) -> &Extents {
        &self.extents
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Bytes of memory the open tables' indexes and filters hold (removed ones still waiting included).
    pub fn table_memory(&self) -> usize {
        self.version.memory() + self.reclaim.iter().map(|t| t.memory()).sum::<usize>()
    }

    /// A commit's I/O failed: nothing more is written until a restart recovers.
    pub fn is_poisoned(&self) -> bool {
        self.manifest.is_poisoned()
    }

    /// Whether a flush or commit is running.
    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// The extents of removed tables still held by a read (an older [`Version`]): in use until
    /// [`reclaim`](Self::reclaim) finds them let go.
    pub fn reclaiming(&self) -> impl Iterator<Item = crate::Extent> + '_ {
        self.reclaim.iter().map(|t| t.extent())
    }

    /// Frees the extents of removed tables no read holds any more; returns the pages freed.
    pub fn reclaim(&mut self) -> u64 {
        let mut freed = 0;
        let extents = &mut self.extents;
        self.reclaim.retain(|t| {
            if Rc::strong_count(t) > 1 {
                return true;
            }
            // The extent was reserved or allocated for this table and freed nowhere else.
            if extents.free(t.extent()).is_ok() {
                freed += t.extent().pages;
            }
            false
        });
        freed
    }

    /// Starts a commit removing the tables `ids` (FLUSHALL; tests). Their extents are reused only once the removal
    /// is durable and no read holds them ([`reclaim`](Self::reclaim)); their cached blocks are dropped then. A
    /// compaction running over one of them fails at its commit (`CompactError::Stale`).
    pub fn begin_remove(&mut self, ids: &[u64]) -> Result<Commit, CommitError> {
        if self.busy {
            return Err(CommitError::Busy);
        }
        let mut edits = Vec::new();
        edits.try_reserve_exact(ids.len()).map_err(|_| CommitError::OutOfMemory)?;
        edits.extend(ids.iter().map(|&id| Edit::RemoveTable(id)));
        // Everything that can fail comes before the stage: a staged commit must reach its `Commit`.
        let mut remove = Vec::new();
        remove.try_reserve_exact(ids.len()).map_err(|_| CommitError::OutOfMemory)?;
        remove.extend_from_slice(ids);
        self.manifest.stage(&edits, self.cfg.layout.table_pages())?;
        self.busy = true;
        Ok(Commit { remove, done: false })
    }

    /// Starts a commit of only a new checkpoint (a flush of an empty memtable does this itself).
    pub(crate) fn stage(&mut self, edits: &[Edit<'_>]) -> Result<(), CommitError> {
        self.manifest.stage(edits, self.cfg.layout.table_pages())
    }
}

/// A manifest commit removing tables ([`Engine::begin_remove`]).
#[derive(Debug)]
pub struct Commit {
    remove: Vec<u64>,
    done: bool,
}

impl Commit {
    /// The next I/O, `None` once done.
    pub fn io<'a>(&self, engine: &'a Engine) -> Option<Io<'a>> {
        if self.done { None } else { engine.manifest.io() }
    }

    /// The I/O [`io`](Self::io) gave is done; `true` once the removal is durable (the tables are gone from reads).
    pub fn io_done(&mut self, engine: &mut Engine) -> bool {
        if self.done || !engine.manifest.io_done() {
            return self.done;
        }
        self.done = true;
        engine.busy = false;
        let old = engine.version.clone();
        if let Some(v) = old.without(&self.remove) {
            engine.version = Rc::new(v);
            for t in old.tables().iter().filter(|t| self.remove.contains(&t.id())) {
                engine.reclaim.push(t.clone());
            }
            engine.cache.invalidate(&self.remove);
        } else {
            // No memory for the new list: keep reading the removed tables (their extents stay in use) rather than
            // fail; the manifest on disk no longer has them, so the next recovery frees them.
        }
        // What a cleanup ran against is gone or lies over other tables now: every delete counts as new.
        engine.clear_baseline();
        drop(old);
        engine.reclaim();
        true
    }

    /// Gives up: the commit's writes may have reached the disk, so the engine refuses further commits until a
    /// restart recovers the manifest.
    pub fn abandon(self, engine: &mut Engine) {
        if !self.done {
            engine.manifest.fail();
            engine.busy = false;
        }
    }
}
