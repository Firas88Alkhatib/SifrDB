//! The LSM manifest (`crates/lsm`, roadmap 7.3a). Mode 0: `lsm::decode` on one record: it never panics and accepts
//! only canonical encodings (an edit it returns encodes back to exactly the input). Mode 1: a manifest half written
//! with valid sector CRCs (`wal::Writer`, the half's log id for the claimed generation) from records taken from the
//! input, in batches the input chooses, into either half of a small range; `lsm::recover` over it never panics, and
//! a recovery that succeeds has a consistent state (live tables inside the area, apart, ids below the next id, the
//! checkpoint consistent) whose generation is the one written.

#![no_main]

use std::convert::Infallible;

use libfuzzer_sys::fuzz_target;
use lsm::{Config, ReadDisk, decode, encode, encoded_len, half_log_id};
use sifrdb_fuzz::{Reader, crc};
use wal::{
    Resume, Writer,
    superblock::{Layout, Region},
};

const BLOCK: u64 = 512;
const BPP: u64 = 8;

struct Disk(Vec<u8>);

impl ReadDisk for Disk {
    type Error = Infallible;

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Infallible> {
        let at = (lba * BLOCK) as usize;
        assert!(at + buf.len() <= self.0.len(), "read past the disk: block {lba}, {} bytes", buf.len());
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
}

fuzz_target!(|data: &[u8]| {
    let crc = crc();
    let mut r = Reader::new(data);
    if r.u8() & 1 == 0 {
        let b = r.rest();
        if let Ok(e) = decode(b) {
            let mut out = Vec::new();
            encode(&e, &mut out);
            assert_eq!(out, b, "not canonical");
            assert_eq!(encoded_len(&e), b.len());
        }
        return;
    }
    // A range: header page, a manifest of two halves of 4 pages, a log of 4 sectors, 16 table pages.
    let half_pages = 4u64;
    let page = |p: u64| Region { start: p * BPP, blocks: 0 };
    let layout = Layout {
        block_size: BLOCK as u32,
        manifest: Region { blocks: 2 * half_pages * BPP, ..page(1) },
        wal: Region { blocks: 4 * BPP, ..page(1 + 2 * half_pages) },
        tables: Region { blocks: 16 * BPP, ..page(5 + 2 * half_pages) },
    };
    let base = 0x51F2_0001;
    let cfg = Config { layout, log_id: base, crc, hash_seed: 0, bits_per_key: 10, restart_interval: 16 };
    let mut disk = vec![0u8; (layout.tables.end() * BLOCK) as usize];
    let flags = r.u8();
    let half = u64::from(flags & 1);
    let generation = u64::from(r.u8()).max(1);
    let wcfg = wal::Config::new(4096, half_pages, half_pages as u32, half_log_id(crc, base, generation), crc).unwrap();
    let b = || vec![0u8; wcfg.batch_bytes()];
    let mut w = Writer::new(wcfg, [b(), b()], Resume::FRESH).unwrap();
    let mut first = true;
    let mut written = 0;
    while !r.is_empty() && written < 8 {
        // A batch of up to 4 records, each `len` bytes of the input; the first record of the half is the generation
        // unless the flags say otherwise.
        let n = 1 + r.u8() % 4;
        for _ in 0..n {
            let rec: Vec<u8> = if first && flags & 2 == 0 {
                let mut v = vec![1u8];
                v.extend_from_slice(&generation.to_le_bytes());
                v
            } else {
                let len = usize::from(r.u16()) % 700;
                r.bytes(len).to_vec()
            };
            first = false;
            if w.append(&rec).is_err() {
                break;
            }
        }
        let Ok(Some(s)) = w.seal() else { break };
        let (_, buf) = w.in_flight().unwrap();
        for run in s.runs() {
            let at = ((layout.manifest.start + (half * half_pages + run.slot) * BPP) * BLOCK) as usize;
            let from = run.first as usize * 4096;
            let len = run.sectors as usize * 4096;
            disk[at..at + len].copy_from_slice(&buf[from..from + len]);
        }
        w.complete().unwrap();
        written += 1;
    }
    let mut d = Disk(disk);
    if let Ok(rec) = lsm::recover(cfg, 1, &mut d) {
        let s = rec.engine.manifest().state();
        assert!(rec.generation == 0 || rec.generation == generation);
        assert_eq!(s.generation, rec.generation);
        assert!(s.checkpoint.is_consistent());
        let mut ext: Vec<_> = s.tables().values().map(|t| t.extent).collect();
        ext.sort();
        for t in s.tables().values() {
            assert!(t.id < s.next_table_id && t.extent.end() <= layout.table_pages());
        }
        for p in ext.windows(2) {
            assert!(p[0].end() <= p[1].page, "tables overlap");
        }
        // The log region is blank: nothing to replay.
        let r = lsm::replay(&rec, &mut d, |_, _| Ok(())).map(|r| r.replayed);
        assert!(matches!(r, Ok(0) | Err(_)), "{r:?}");
    }
});
