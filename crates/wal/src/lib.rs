//! SifrDB's write-ahead log (roadmap 6.1, ADR 0002): the on-disk format, a group commit [`Writer`] and [`recover`].
//! One log per core, in that core's LBA range; this crate only sees sectors and slots, the kernel does the I/O.
//!
//! # Format
//!
//! The log is a sequence of sectors of the device's block size `S` (512..=4096, a power of two). Sector `seq` lives
//! in slot `seq % region_sectors` of the region, so the log can wrap once checkpoints (M7) free its start; recovery
//! is given the start. A group commit (a *batch*) is a run of whole sectors written by one write; a sector, once part
//! of a durable batch, is never rewritten while recovery still needs it. All integers are little-endian.
//!
//! Sector:
//!
//! | offset | bytes | field |
//! |---|---|---|
//! | 0 | 4 | magic `"SWAL"` |
//! | 4 | 1 | version (1) |
//! | 5 | 1 | flags (0) |
//! | 6 | 2 | `used`: payload bytes in this sector (`<= S - 32`) |
//! | 8 | 8 | `seq` |
//! | 16 | 4 | `batch_off`: `seq` minus the batch's first `seq` |
//! | 20 | 4 | `batch_len`: sectors in the batch |
//! | 24 | 4 | `prev`: the CRC of the previous sector of the log (the chain); 0 for sector 0 |
//! | 28 | 4 | `crc`: CRC32C of the log id (4 bytes), then bytes `0..28` and `32..S` |
//! | 32 | `S - 32` | payload (bytes past `used` are zero) |
//!
//! The payloads of a batch's sectors, in order and cut to `used`, form its record stream: full sectors, at most one
//! partial sector, then empty padding sectors. Records tile the stream; they may span sectors but never batches:
//!
//! | offset | bytes | field |
//! |---|---|---|
//! | 0 | 8 | LSN (the previous record's plus one; a new log starts at 1) |
//! | 8 | 4 | `len` |
//! | 12 | 4 | CRC32C of bytes `0..12` and the data |
//! | 16 | `len` | data (opaque here; 6.2 defines the KV encoding) |
//!
//! No per-sector fragment headers (FULL/FIRST/MIDDLE/LAST as in LevelDB): they let a reader resynchronize after a bad
//! block, and recovery never does (it stops, or reports corruption), so the stream form saves the bytes.
//!
//! # Torn writes and corruption
//!
//! One batch is in flight at a time, and it is acknowledged only after all of it is durable. A crash can leave it
//! torn: any subset of its sectors written (a device does not order the sectors of one write), some only partly.
//! Recovery accepts a batch only when all of its sectors are well formed (magic, version, `seq` equal to the slot's
//! expected one, CRC seeded with this log's id, so sectors of an earlier log in the same region never count), agree
//! on the batch's shape, and chain (`prev` equals the previous sector's CRC). It stops at the first batch that is
//! not, so it returns exactly the acknowledged records plus, possibly, the whole last batch
//! if it landed but was not acknowledged; never a part of a batch. Sectors of an older lap carry an older `seq` and
//! end the log.
//!
//! Where the log ends, recovery looks `2 * batch_sectors` sectors further:
//! - a well-formed sector whose batch starts *after* the end means a later batch was written, which only happens once
//!   the batch at the end was durable: that batch was damaged after the fact, and recovery returns
//!   [`Corruption::LaterBatch`] instead of silently dropping acknowledged data;
//! - well-formed sectors of the batch at the end are leftovers of a torn write. `batch_off`, `batch_len` and the
//!   chain already reject a leftover after any batch that later takes the same place; as defense in depth the
//!   writer's first batch also pads over all of them ([`Recovered::pad_through`]), so they are gone from the disk.
//!
//! Damage that cannot be told from a torn write is truncated: a damaged sector in the *last* batch, or a damaged
//! batch whose successor's sectors are all damaged too. Telling these apart needs a durable pointer to the log's end
//! (a checkpoint, M7).
//!
//! Starts are range-checked ([`Config::start_ok`]) so no sequence number or LSN of one lap can overflow.
//!
//! # CRC32C
//!
//! [`Crc32c`]: the caller picks the SSE4.2 version after a CPUID check (software: about 3 GB/s; SSE4.2: about
//! 15 GB/s for 4 KiB on the dev host, one `crc32` dependency chain). Three interleaved chains combined with a shift
//! table would be faster still, if it ever matters next to the NVMe write.
//!
//! Sources: RFC 3720 B.4 (CRC32C test vectors), Intel SDM Vol. 2A `CRC32`; the design follows LevelDB's log format
//! (checksummed records, torn tail dropped) and PostgreSQL's WAL (page address check against stale pages, a back
//! link to the previous record), with RocksDB's recyclable-log reasoning for slot reuse.

#![no_std]

#[cfg(test)]
extern crate std;

mod format;
mod recover;
pub mod superblock;
mod writer;

pub use crc32c::Crc32c;
pub use format::{
    Config, ConfigError, MAGIC, MAX_SECTOR, MIN_SECTOR, Position, RECORD_HEADER_LEN, SECTOR_HEADER_LEN, VERSION,
    sector_seq,
};
pub use recover::{Chunks, Corruption, Record, RecoverError, Recovered, SectorSource, SliceSource, recover};
pub use writer::{AppendError, Resume, Run, SealError, Sealed, SectorBuf, StateError, Writer};
