//! Micro-benchmarks, logged and not asserted: `cargo test -p wal --release --test bench -- --ignored --nocapture`.

use std::hint::black_box;
use std::time::Instant;

use wal::{AppendError, Config, Crc32c, Position, Resume, SliceSource, Writer, recover};

fn impls() -> Vec<(&'static str, Crc32c)> {
    let mut v = vec![("software", Crc32c::SOFTWARE)];
    if std::is_x86_feature_detected!("sse4.2") {
        // SAFETY: just detected.
        v.push(("sse4.2", unsafe { Crc32c::sse42() }));
    }
    v
}

#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn crc_throughput() {
    for (name, crc) in impls() {
        for size in [64usize, 4096, 65536] {
            let buf: Vec<u8> = (0..size).map(|i| i as u8).collect();
            let rounds = (1usize << 30) / size;
            let start = Instant::now();
            let mut c = 0;
            for _ in 0..rounds {
                c ^= crc.checksum(black_box(&buf));
            }
            black_box(c);
            let s = start.elapsed().as_secs_f64();
            println!("crc32c {name:>8} {size:>6} B: {:6.2} GB/s", (rounds * size) as f64 / s / 1e9);
        }
    }
}

const SECTOR: u32 = 4096;
const BATCH: u32 = 16;

#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn append_seal_and_recover_throughput() {
    for (name, crc) in impls() {
        for rec in [64usize, 1024] {
            // A 64 MiB region, written once from the start (no wrap), then recovered.
            let region = 16384u64;
            let cfg = Config::new(SECTOR, region, BATCH, 1, crc).unwrap();
            let buf = || vec![0u8; cfg.batch_bytes()];
            let mut w = Writer::new(cfg, [buf(), buf()], Resume::FRESH).unwrap();
            let mut disk = vec![0u8; region as usize * SECTOR as usize];
            let payload = vec![0x5Au8; rec];
            let size = SECTOR as usize;
            let (mut records, mut batches) = (0u64, 0u64);
            let mut append_s = 0.0;
            let mut seal_s = 0.0;
            loop {
                let t = Instant::now();
                let full = loop {
                    match w.append(black_box(&payload)) {
                        Ok(_) => records += 1,
                        Err(e) => break e,
                    }
                };
                append_s += t.elapsed().as_secs_f64();
                let t = Instant::now();
                let Some(sealed) = w.seal().unwrap() else { break };
                seal_s += t.elapsed().as_secs_f64();
                let (_, b) = w.in_flight().unwrap();
                for run in sealed.runs() {
                    let at = run.slot as usize * size;
                    let from = run.first as usize * size;
                    let n = run.sectors as usize * size;
                    disk[at..at + n].copy_from_slice(&b[from..from + n]);
                }
                w.complete().unwrap();
                batches += 1;
                if full == AppendError::NeedsFlush {
                    break;
                }
            }
            let bytes = records as f64 * rec as f64;
            println!(
                "{name:>8} {rec:>5} B records: append {:5.1} ns/record ({:5.2} GB/s of data), seal {:5.2} us/batch \
                 of {BATCH} sectors; {records} records in {batches} batches",
                append_s * 1e9 / records as f64,
                bytes / append_s / 1e9,
                seal_s * 1e6 / batches as f64,
            );
            let mut rbuf = vec![0u8; cfg.batch_bytes()];
            let t = Instant::now();
            let mut n = 0u64;
            let mut src = SliceSource::new(&disk, SECTOR);
            let r = recover(&cfg, &mut src, Position::GENESIS, &mut rbuf, |r| {
                n += 1;
                black_box(r.as_contiguous());
            })
            .unwrap();
            let s = t.elapsed().as_secs_f64();
            assert_eq!(n, records);
            println!(
                "{name:>8} {rec:>5} B records: recovery {:6.0} MB/s of log ({:5.1} ns/record)",
                r.next.seq as f64 * f64::from(SECTOR) / s / 1e6,
                s * 1e9 / records as f64
            );
        }
    }
}
