//! Block devices (roadmap 5.2): what the storage engine (WAL, LSM; M6–M7) sees of a disk, independent of NVMe.
//!
//! A [`BlockDevice`] is a per-core handle on that core's share of a disk: blocks `0..blocks()` of its own range, which
//! no other core touches (ADR 0002: a WAL and an LSM per core). Reads and writes are futures that run on the core's
//! reactor: they submit when first polled, wait for the device's completion (the core's device poll finds it and
//! wakes the task), and resolve to `Ok(())` or an [`IoError`]. A full queue is backpressure, not an error: the
//! future waits for room. Nothing allocates on the heap and nothing locks.
//!
//! # Buffers
//!
//! Data moves in 4 KiB [`DmaBuf`]s of the core's pool (`SizeClass::Block`), passed as `&mut [Option<DmaBuf>]`: exactly
//! [`pages_for`] pages for the transfer, each `Some`, in transfer order (the first byte of block `lba` at the start of
//! page 0). While the I/O runs the device owns the pages (the entries are `None`); when it resolves they are back, with
//! the read data or as written, also after an error status. Only if the queue broke (a timeout, a controller failure)
//! or went away while the command was in flight do they stay `None`: the device may still write them, so they are
//! freed only after the controller's confirmed reset, or leaked. Dropping the future while the command is in flight
//! hands the pages to the queue, which returns them to the pool once the device is done.

use core::future::Future;

use nvme_core::cqe::Status;

use crate::dma::{DmaBuf, DmaError, SizeClass};

/// Why a block I/O failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoError {
    /// Blocks `lba..lba + blocks` are not all inside the handle's `0..size` (or `blocks` is 0): refused before
    /// anything was submitted.
    OutOfRange { lba: u64, blocks: u64, size: u64 },
    /// The page slice does not fit the transfer: not [`pages_for`] entries, an entry is `None`, or a page is not a
    /// 4 KiB block buffer. Refused before anything was submitted.
    Buffers,
    /// The device completed a command with an error status.
    Status { opcode: u8, status: Status },
    /// This core has no I/O queue (none was set up, or it was torn down, also while the command was in flight).
    NoQueue,
    /// The queue is unusable: a command timed out, the controller failed or broke the queue protocol.
    Broken,
    /// A PRP list page could not be allocated from this core's pool (retry later).
    Dma(DmaError),
}

/// Pages of 4 KiB a transfer of `blocks` blocks of `block_size` bytes needs.
pub const fn pages_for(block_size: u32, blocks: u64) -> usize {
    (blocks * block_size as u64).div_ceil(SizeClass::Block.size() as u64) as usize
}

/// A core's share of a block device (module docs).
pub trait BlockDevice {
    /// A read, write or flush in progress.
    type Io<'a>: Future<Output = Result<(), IoError>> + 'a
    where
        Self: 'a;

    /// Bytes per block.
    fn block_size(&self) -> u32;

    /// Blocks this handle may use: `0..blocks()`.
    fn blocks(&self) -> u64;

    /// Reads `blocks` blocks from `lba` into `pages` (module docs).
    fn read<'a>(&'a self, lba: u64, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Self::Io<'a>;

    /// Writes `blocks` blocks at `lba` from `pages` (module docs). Durable only after a [`flush`](Self::flush).
    fn write<'a>(&'a self, lba: u64, blocks: u64, pages: &'a mut [Option<DmaBuf>]) -> Self::Io<'a>;

    /// Makes every write completed before it durable (the device's volatile write cache).
    fn flush(&self) -> Self::Io<'_>;
}
