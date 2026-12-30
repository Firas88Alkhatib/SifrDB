//! DMA memory (roadmap 3.2): memory a device reads and writes by physical address.
//!
//! x86 DMA is cache-coherent, so device memory is ordinary write-back RAM; everything here comes from LLFree (never
//! the heap) and is reached through the physical-memory window (`virt = phys + offset`, `memory::mapping`), so a
//! buffer's physical range is contiguous exactly when its frames are. Two kinds:
//!
//! - [`DmaRegion`] (cold path: rings, queues, PRP-list pages at driver init): one physically contiguous LLFree block,
//!   size rounded up to 4 KiB, aligned to 4 KiB or 2 MiB ([`RegionAlign`]), **zeroed** (a device reads a ring before
//!   the driver wrote every entry), freed on drop. Typed views for plain-data types ([`DmaPod`]).
//! - [`DmaBuf`] (hot path: packets, data blocks): fixed-size buffers from per-core pools ([`alloc`]), carved from 2 MiB
//!   frames by `dma-pool` (`crates/pool`). No heap allocation, no locks, no atomics on the owner core; a buffer
//!   dropped on another core goes back to its owner through a lock-free stack. See `pool.rs`.
//!
//! # Contract with `enable_bus_master`
//!
//! A device may only be given addresses of memory its driver owns, and how it may use them depends on what the CPU
//! can still reach (a device write under a live `&[u8]`/`&mut [u8]` is a data race):
//!
//! - A **live** `DmaBuf` or `DmaRegion` (the CPU holds the handle and may take `as_bytes`/`as_bytes_mut`/`view`
//!   borrows at any time): the device may only **read** it (a transmit packet, a write command's data block).
//! - Memory the device **writes** (receive buffers, read data, completion entries): a `DmaBuf` lent with
//!   [`DmaBuf::into_raw`] (no handle exists until [`DmaBuf::from_raw`] after the completion), or a `DmaRegion` (e.g. a
//!   completion queue or used ring) accessed only through [`DmaRegion::ptr_at`] with volatile reads and writes, with
//!   no `as_bytes`/`view` borrow held while the device may write.
//!
//! Ownership must outlive the device's use: quiesce the device before dropping the region or buffer, and on a timeout
//! where the device may still write, leak it ([`DmaRegion::leak`], or never `from_raw` the id).

mod pool;
mod region;
#[cfg(test)]
mod tests;

pub use dma_pool::{BufId, SizeClass};
#[cfg(test)]
pub(crate) use pool::CARVE_LIMIT;
pub(crate) use pool::CorePools;
/// Test hook: takes back this core's remote frees now (other modules' tests count buffers in use).
#[cfg(test)]
pub(crate) use pool::reclaim;
pub use pool::{DmaBuf, PoolStats, alloc, ensure_carved, init, stats};
pub use region::{DmaPod, DmaRegion, RegionAlign};

/// Why a DMA allocation failed.
///
/// [`alloc`] returns only `NotReady`, `Exhausted` and `OutOfMemory`; [`DmaRegion::new`] returns only `ZeroLength`,
/// `TooLarge` and `OutOfMemory` (it does not need the pools, so never `NotReady`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaError {
    /// [`alloc`]: the pools are not set up yet (before `dma::init` finished): a caller bug, not a shortage.
    NotReady,
    /// [`alloc`]: this core's pool of the class is at its cap and every buffer is in use (live, lent, or dropped on
    /// another core and not yet back): retry after frees.
    Exhausted,
    /// [`alloc`] or [`DmaRegion::new`]: the frame allocator has no free block of the needed size (a 2 MiB frame for a
    /// pool chunk, or the region's block): retry later, or use less.
    OutOfMemory,
    /// [`DmaRegion::new`]: a region of 0 bytes.
    ZeroLength,
    /// [`DmaRegion::new`]: a region larger than the frame allocator's largest block (`llfree::TREE_ORDER`, 64 MiB).
    TooLarge,
}

/// Most 2 MiB chunks of [`SizeClass::Packet`] buffers per core: 8 (16 MiB, 8192 buffers). A virtio-net queue pair of
/// 1024 descriptors each (4.3: one per core) keeps up to 2048 buffers posted, which leaves 3/4 of the pool for packets
/// being processed or queued for transmit.
pub const PACKET_CAP_CHUNKS: usize = 8;
/// Most 2 MiB chunks of [`SizeClass::Block`] buffers per core: 12 (24 MiB, 6144 buffers): two log batches of the
/// largest record and the reserve of everything else that writes or reads the disk (`kv::wal::POOL_RESERVE`; a const
/// assert there).
pub const BLOCK_CAP_CHUNKS: usize = 12;

/// Most chunks per core of `class`: the cap every pool grows to on demand (never shrinks).
pub const fn cap_chunks(class: SizeClass) -> usize {
    match class {
        SizeClass::Packet => PACKET_CAP_CHUNKS,
        SizeClass::Block => BLOCK_CAP_CHUNKS,
    }
}

// Each pool's buffers must fit a `BufId` index.
const _: () = {
    let mut i = 0;
    while i < SizeClass::COUNT {
        let class = SizeClass::ALL[i];
        assert!(cap_chunks(class) > 0 && cap_chunks(class) * class.per_chunk() <= dma_pool::MAX_BUFFERS);
        i += 1;
    }
};
