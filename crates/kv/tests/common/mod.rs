//! Test support for the memtable tests (roadmap 7.3b-i): a core's range in memory with an LSM engine and its tables,
//! flushes of a frozen store or of a map, table reads (`lsm::Get`), a write-ahead log, and a model of the keyspace.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::rc::Rc;

use kv::{
    Memtables, Store,
    exec::TableState,
    scan::{Scan, ScanResult, ScanStep},
};
use lsm::{Checkpoint, Config, Engine, FlushPlan, Found, GetStep, Io, Lookup, ReadDisk, Version};
use wal::{
    Crc32c, Position, Resume, Writer,
    superblock::{Layout, Region},
};

pub const BLOCK: usize = 512;
pub const PAGE: usize = 4096;
const BPP: u64 = (PAGE / BLOCK) as u64;
pub const WAL_BATCH: u32 = 4;

/// A weak hash: many collisions, so equality decides.
pub fn h(key: &[u8]) -> u64 {
    key.iter().fold(key.len() as u64, |a, &b| a.wrapping_mul(31).wrapping_add(u64::from(b))) % 5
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

/// A disk in memory (no write cache: these tests do not crash it).
pub struct Disk(pub Vec<u8>);

impl Disk {
    pub fn write(&mut self, lba: u64, bytes: &[u8]) {
        let at = lba as usize * BLOCK;
        self.0[at..at + bytes.len()].copy_from_slice(bytes);
    }

    pub fn read_vec(&self, lba: u64, blocks: u64) -> Vec<u8> {
        let at = lba as usize * BLOCK;
        self.0[at..at + blocks as usize * BLOCK].to_vec()
    }
}

impl ReadDisk for Disk {
    type Error = ();

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), ()> {
        let at = lba as usize * BLOCK;
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
}

pub fn config() -> Config {
    let r = |start: u64, pages: u64| Region { start: start * BPP, blocks: pages * BPP };
    let (manifest, wal, tables) = (8, 64, 2048);
    let layout = Layout {
        block_size: BLOCK as u32,
        manifest: r(1, manifest),
        wal: r(1 + manifest, wal),
        tables: r(1 + manifest + wal, tables),
    };
    Config {
        layout,
        log_id: 0x51F2_0001,
        crc: Crc32c::SOFTWARE,
        hash_seed: 0xC0FFEE,
        bits_per_key: 10,
        restart_interval: 4,
    }
}

/// An engine over a disk, with a log, and the checkpoint position to hand flushes.
pub struct Lsm {
    pub disk: Disk,
    pub engine: Engine,
    pub wal: Writer<Vec<u8>>,
    /// Flushes so far without a log (`flush_map`): their checkpoint is synthetic.
    pub fake_seq: u64,
}

impl Lsm {
    pub fn new() -> Lsm {
        let cfg = config();
        let wcfg = wal::Config::new(4096, cfg.layout.wal_sectors(), WAL_BATCH, cfg.log_id, cfg.crc).unwrap();
        let b = || vec![0u8; wcfg.batch_bytes()];
        Lsm {
            disk: Disk(vec![0; cfg.layout.tables.end() as usize * BLOCK]),
            engine: Engine::format(cfg).unwrap(),
            wal: Writer::new(wcfg, [b(), b()], Resume::FRESH).unwrap(),
            fake_seq: 0,
        }
    }

    pub fn version(&self) -> Rc<Version> {
        self.engine.version()
    }

    /// Writes the log's active batch to the disk and completes it (durable: no write cache here).
    pub fn commit_log(&mut self) {
        let Some(sealed) = self.wal.seal().unwrap() else { return };
        let l = self.engine.config().layout;
        let per = u64::from(wal::superblock::WAL_SECTOR) / BLOCK as u64;
        let (_, buf) = self.wal.in_flight().unwrap();
        for run in sealed.runs() {
            let bytes = &buf[run.first as usize * 4096..(run.first + run.sectors) as usize * 4096];
            self.disk.write(l.wal.start + run.slot * per, bytes);
        }
        self.wal.complete().unwrap();
    }

    /// Writes `entries` (sorted, unique keys) as a table with `plan`.
    pub fn write_table<'a>(&mut self, plan: FlushPlan, entries: impl Iterator<Item = (&'a [u8], Lookup<'a>)>) {
        let mut f = self.engine.begin_flush(plan).expect("begin_flush");
        for (k, v) in entries {
            f.add(k, v).expect("add");
            while let Some(io) = f.io(&self.engine) {
                match io {
                    Io::Write { lba, bytes } => self.disk.write(lba, bytes),
                    Io::Flush => unreachable!(),
                }
                assert_eq!(f.io_done(&mut self.engine).unwrap(), None);
            }
        }
        f.finish(&mut self.engine).expect("finish");
        loop {
            match f.io(&self.engine).expect("an I/O") {
                Io::Write { lba, bytes } => self.disk.write(lba, bytes),
                Io::Flush => {}
            }
            if f.io_done(&mut self.engine).expect("io_done").is_some() {
                break;
            }
        }
    }

    /// Flushes `m` (key -> value or tombstone) as a table, with a synthetic checkpoint (no log).
    pub fn flush_map(&mut self, m: &BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        self.fake_seq += 1;
        let lsn = self.fake_seq * 10;
        let checkpoint = Checkpoint { position: Position { seq: self.fake_seq, next_lsn: lsn + 1, chain: 0 }, lsn };
        let plan = FlushPlan {
            entries: m.len() as u64,
            key_bytes: m.keys().map(|k| k.len() as u64).sum(),
            value_bytes: m.values().map(|v| v.as_ref().map_or(0, |v| v.len() as u64)).sum(),
            expiring: 0,
            min_lsn: lsn,
            max_lsn: lsn,
            checkpoint,
        };
        self.write_table(plan, m.iter().map(|(k, v)| (&k[..], v.as_deref().map_or(Lookup::Deleted, Lookup::plain))));
    }

    /// Flushes a frozen store through its flush order (bounded steps of `budget`) with a synthetic checkpoint.
    pub fn flush_store(&mut self, frozen: &Store, budget: usize) {
        let mut order = frozen.flush_order().unwrap();
        let mut steps = 0;
        while !order.step(budget).unwrap() {
            steps += 1;
            assert!(steps < 1_000_000);
        }
        self.fake_seq += 1;
        let lsn = frozen.lsn_range().map_or(self.fake_seq * 10, |r| r.1.max(self.fake_seq * 10));
        let checkpoint = Checkpoint { position: Position { seq: self.fake_seq, next_lsn: lsn + 1, chain: 0 }, lsn };
        let plan = order.plan(checkpoint).unwrap();
        assert_eq!(plan.entries as usize, frozen.entries());
        let entries: Vec<(&[u8], Lookup<'_>)> = order.entries().unwrap().map(|e| (e.key, e.value)).collect();
        assert!(entries.windows(2).all(|w| w[0].0 < w[1].0), "flush order not strictly ascending");
        self.write_table(plan, entries.into_iter());
    }

    /// The key's state in the tables (`lsm::Get` over the disk), owned.
    pub fn get(&self, key: &[u8]) -> Owned {
        let mut g = self.engine.get(key);
        loop {
            match g.step() {
                GetStep::Absent => return Owned::Absent,
                GetStep::Read { lba, blocks } => {
                    let bytes = self.disk.read_vec(lba, blocks);
                    match g.feed(&bytes).unwrap() {
                        None => continue,
                        Some(Found::Deleted) => return Owned::Deleted,
                        Some(Found::Value { data, .. }) => return Owned::Value(data.to_vec()),
                    }
                }
            }
        }
    }

    /// Runs `scan` to its end, feeding reads from the disk; `between` runs after every step (writes meanwhile).
    pub fn run_scan(
        &self,
        mem: &mut Memtables,
        mut scan: Scan,
        budget: usize,
        mut between: impl FnMut(&mut Memtables),
    ) -> ScanResult {
        loop {
            match scan.step(h, budget).unwrap() {
                ScanStep::Read { lba, blocks } => scan.feed(&self.disk.read_vec(lba, blocks)).unwrap(),
                ScanStep::Yield => {}
                ScanStep::Done => return scan.finish(),
            }
            between(mem);
        }
    }
}

/// A table state, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owned {
    Value(Vec<u8>),
    Deleted,
    Absent,
}

impl Owned {
    pub fn state(&self) -> TableState<'_> {
        match self {
            Owned::Value(v) => TableState::plain(v),
            Owned::Deleted => TableState::Deleted,
            Owned::Absent => TableState::Absent,
        }
    }
}
