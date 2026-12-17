//! Per-core I/O queue logic (roadmap 5.2): how many queue pairs the controller grants, each core's range of logical
//! blocks, splitting a transfer at the controller's limit, and the submission tracker (command identifiers, the
//! in-flight table, queue full).
//!
//! - **Queue count** (NVMe Base 2.0, 5.27.1.5 "Number of Queues"): the host asks with Set Features before creating
//!   any I/O queue; DW0 of the completion holds NSQA (15:0) and NCQA (31:16), 0-based, which may be more or fewer
//!   than asked for (QEMU answers its `max_ioqpairs` whatever was asked). The host uses at most the smaller of what it
//!   asked and what was granted.
//! - **LBA ranges**: the namespace is split into equal ranges, one per core, each a multiple of [`RANGE_ALIGN`] bytes
//!   (so ranges start on 1 MiB boundaries too); what is left after the last range is not used. A core reaches only its
//!   own range: [`LbaRange::absolute`] refuses anything outside before a command is built.
//! - **Transfer limit**: MDTS (Identify Controller, in units of the minimum page size; 0 = no limit) caps the bytes of
//!   one command (QEMU fails a larger one with Invalid Field); NLB is 16 bits (65536 blocks); one PRP list page caps
//!   the pages ([`crate::prp::MAX_PAGES`]). [`split`] cuts a larger transfer into commands of at most that size.
//! - **Tracker**: a command identifier per command, unique among the commands in flight on its queue (NVMe Base 2.0,
//!   4.1 CDW0.CID). At most `entries − 1` are taken at a time, so the submission queue never fills and the
//!   completion queue (same size) never overflows (3.3.1.5: the controller must not post to a full completion queue,
//!   and a queue of n entries holds n − 1).

use crate::{cmd::MAX_BLOCKS, prp};

/// The I/O submission and completion queues granted, 1-based, from Set Features Number of Queues' DW0.
pub const fn granted_queues(dw0: u32) -> (u32, u32) {
    ((dw0 & 0xFFFF) + 1, (dw0 >> 16) + 1)
}

/// Alignment and granularity of every core's range, in bytes.
pub const RANGE_ALIGN: u64 = 1 << 20;

/// A core's logical blocks: `start..start + blocks` of the namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LbaRange {
    pub start: u64,
    pub blocks: u64,
}

/// A transfer outside the caller's range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfRange {
    pub lba: u64,
    pub blocks: u64,
    /// The range's size in blocks.
    pub size: u64,
}

impl LbaRange {
    /// Range `index` of `count` equal ranges of a namespace of `nsze` blocks of `1 << lbads` bytes: each the largest
    /// multiple of [`RANGE_ALIGN`] that fits `count` times. `None` if `index ≥ count`, `count` is 0, `lbads` is above
    /// 20 (a block larger than the alignment), or the namespace is smaller than `count` MiB.
    pub const fn of(nsze: u64, lbads: u8, count: u32, index: u32) -> Option<LbaRange> {
        if count == 0 || index >= count || lbads > 20 {
            return None;
        }
        // `nsze << lbads` may overflow for a huge namespace: work in MiB units instead.
        let per_mib = nsze / (RANGE_ALIGN >> lbads) / count as u64;
        if per_mib == 0 {
            return None;
        }
        let blocks = per_mib * (RANGE_ALIGN >> lbads);
        Some(LbaRange { start: index as u64 * blocks, blocks })
    }

    /// One past the last block.
    pub const fn end(&self) -> u64 {
        self.start + self.blocks
    }

    /// The namespace LBA of block `lba` of this range, if `blocks` blocks from it (at least one) stay inside.
    pub const fn absolute(&self, lba: u64, blocks: u64) -> Result<u64, OutOfRange> {
        let out = OutOfRange { lba, blocks, size: self.blocks };
        if blocks == 0 {
            return Err(out);
        }
        match lba.checked_add(blocks) {
            Some(end) if end <= self.blocks => Ok(self.start + lba),
            _ => Err(out),
        }
    }
}

/// Most logical blocks of `1 << lbads` bytes one command may move: within MDTS (`max_transfer`, bytes; `None` = no
/// limit), the 16-bit NLB and one PRP list page. Always at least one page's worth (blocks are at most a page).
pub const fn max_blocks(max_transfer: Option<u64>, lbads: u8) -> u32 {
    let pages = prp::MAX_PAGES as u64 * prp::PAGE;
    let bytes = match max_transfer {
        Some(m) if m < pages => m,
        _ => pages,
    };
    // At least one page (MDTS is at least one minimum page), rounded down to whole pages: every chunk but the last
    // then ends on a page boundary, so each starts at offset 0 of a page of the caller's buffer.
    let bytes = if bytes < prp::PAGE { prp::PAGE } else { bytes / prp::PAGE * prp::PAGE };
    let blocks = bytes >> lbads;
    if blocks > MAX_BLOCKS as u64 { MAX_BLOCKS } else { blocks as u32 }
}

/// One command's share of a transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// First block (in the caller's numbering).
    pub lba: u64,
    pub blocks: u32,
    /// Bytes into the whole transfer where this chunk's data starts.
    pub byte_offset: u64,
}

impl Chunk {
    /// The index of the page the chunk starts in and the offset into it.
    pub const fn first_page(&self) -> (usize, u32) {
        ((self.byte_offset / prp::PAGE) as usize, (self.byte_offset % prp::PAGE) as u32)
    }

    /// Bytes the chunk moves with blocks of `1 << lbads` bytes.
    pub const fn bytes(&self, lbads: u8) -> u64 {
        (self.blocks as u64) << lbads
    }
}

/// The commands of a transfer of `blocks` blocks from `lba`, in order, each at most `max` blocks (at least 1).
#[derive(Clone, Debug)]
pub struct Split {
    lba: u64,
    left: u64,
    max: u32,
    offset: u64,
    lbads: u8,
}

/// Cuts a transfer of `blocks` blocks of `1 << lbads` bytes from `lba` into chunks of at most `max` blocks (`max` 0 is
/// taken as 1).
pub const fn split(lba: u64, blocks: u64, max: u32, lbads: u8) -> Split {
    Split { lba, left: blocks, max: if max == 0 { 1 } else { max }, offset: 0, lbads }
}

impl Iterator for Split {
    type Item = Chunk;

    fn next(&mut self) -> Option<Chunk> {
        if self.left == 0 {
            return None;
        }
        let blocks = self.left.min(u64::from(self.max)) as u32;
        let chunk = Chunk { lba: self.lba, blocks, byte_offset: self.offset };
        // Wrapping: an LBA past `u64::MAX` is for the device to refuse (LBA Out of Range), not a panic here.
        self.lba = self.lba.wrapping_add(u64::from(blocks));
        self.left -= u64::from(blocks);
        self.offset += u64::from(blocks) << self.lbads;
        Some(chunk)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.left.div_ceil(u64::from(self.max)) as usize;
        (n, Some(n))
    }
}

/// State of one command identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CidState {
    Free,
    /// Taken by [`Tracker::alloc`]; its command is being built (not on the queue yet).
    Reserved,
    /// Its command is on the queue; no completion seen yet.
    InFlight,
    /// Its completion was seen; the caller has not collected it yet.
    Done,
}

/// Why the tracker refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackError {
    /// `limit` identifiers are taken: wait for a completion to be collected (backpressure, not an error).
    Full,
    /// The identifier is not in the state the operation needs (for a completion: not in flight, a device bug).
    State { cid: u16, state: CidState },
    /// The identifier is out of the tracker's range.
    NoSuchCid(u16),
}

/// The command identifiers of one queue: `0..limit` (at most `N`), each `Free` → `Reserved` → `InFlight` → `Done` →
/// `Free` (or `Reserved` → `Free` if the command is never submitted). Taken last-freed first (the hottest slot data).
/// Every operation is O(1).
#[derive(Clone, Debug)]
pub struct Tracker<const N: usize> {
    state: [CidState; N],
    free: [u16; N],
    free_len: usize,
    limit: usize,
    in_flight: usize,
}

impl<const N: usize> Tracker<N> {
    /// A tracker of `limit` identifiers (1..=N, and at most 65536), all free; `None` outside that.
    pub fn new(limit: usize) -> Option<Tracker<N>> {
        if limit == 0 || limit > N || limit > 1 << 16 {
            return None;
        }
        let mut free = [0u16; N];
        // Popped from the end: identifier 0 first.
        for (i, slot) in free.iter_mut().take(limit).enumerate() {
            *slot = (limit - 1 - i) as u16;
        }
        Some(Tracker { state: [CidState::Free; N], free, free_len: limit, limit, in_flight: 0 })
    }

    /// Identifiers in use (not `Free`).
    pub const fn taken(&self) -> usize {
        self.limit - self.free_len
    }

    /// Identifiers `InFlight`.
    pub const fn in_flight(&self) -> usize {
        self.in_flight
    }

    pub const fn limit(&self) -> usize {
        self.limit
    }

    pub const fn is_full(&self) -> bool {
        self.free_len == 0
    }

    pub fn state(&self, cid: u16) -> Option<CidState> {
        self.state.get(usize::from(cid)).copied().filter(|_| usize::from(cid) < self.limit)
    }

    /// Takes a free identifier (`Reserved`). `Full` when `limit` are taken.
    pub fn alloc(&mut self) -> Result<u16, TrackError> {
        if self.free_len == 0 {
            return Err(TrackError::Full);
        }
        self.free_len -= 1;
        let cid = self.free[self.free_len];
        self.state[usize::from(cid)] = CidState::Reserved;
        Ok(cid)
    }

    fn transition(&mut self, cid: u16, from: CidState, to: CidState) -> Result<(), TrackError> {
        let i = usize::from(cid);
        if i >= self.limit {
            return Err(TrackError::NoSuchCid(cid));
        }
        if self.state[i] != from {
            return Err(TrackError::State { cid, state: self.state[i] });
        }
        self.state[i] = to;
        Ok(())
    }

    fn push_free(&mut self, cid: u16) {
        self.free[self.free_len] = cid;
        self.free_len += 1;
    }

    /// `Reserved` → `InFlight`: the command is on the queue.
    pub fn submit(&mut self, cid: u16) -> Result<(), TrackError> {
        self.transition(cid, CidState::Reserved, CidState::InFlight)?;
        self.in_flight += 1;
        Ok(())
    }

    /// `Reserved` → `Free`: the command was never submitted.
    pub fn cancel(&mut self, cid: u16) -> Result<(), TrackError> {
        self.transition(cid, CidState::Reserved, CidState::Free)?;
        self.push_free(cid);
        Ok(())
    }

    /// `InFlight` → `Done`: a completion for `cid` arrived. Any other state is a completion for a command not in flight
    /// (a device bug).
    pub fn complete(&mut self, cid: u16) -> Result<(), TrackError> {
        self.transition(cid, CidState::InFlight, CidState::Done)?;
        self.in_flight -= 1;
        Ok(())
    }

    /// `Done` → `Free`: the caller collected the result.
    pub fn release(&mut self, cid: u16) -> Result<(), TrackError> {
        self.transition(cid, CidState::Done, CidState::Free)?;
        self.push_free(cid);
        Ok(())
    }

    /// The identifiers in `state`, in identifier order.
    pub fn in_state(&self, state: CidState) -> impl Iterator<Item = u16> + '_ {
        (0..self.limit as u16).filter(move |&cid| self.state[usize::from(cid)] == state)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn granted_counts_are_one_based() {
        // QEMU's default `max_ioqpairs` 64: `(64 - 1) | (64 - 1) << 16`.
        assert_eq!(granted_queues(63 | 63 << 16), (64, 64));
        assert_eq!(granted_queues(0), (1, 1));
        assert_eq!(granted_queues(0xFFFF_FFFF), (0x10000, 0x10000));
        assert_eq!(granted_queues(2 | 5 << 16), (3, 6));
    }

    #[test]
    fn ranges_of_the_test_namespace() {
        // xtask's 64 MiB image in 512-byte blocks, 4 cores: 16 MiB each.
        let nsze = (64 << 20) / 512;
        for core in 0..4 {
            assert_eq!(
                LbaRange::of(nsze, 9, 4, core),
                Some(LbaRange { start: u64::from(core) * 32768, blocks: 32768 })
            );
        }
        // 3 cores: 21 MiB each, 1 MiB left over.
        let r = LbaRange::of(nsze, 9, 3, 2).unwrap();
        assert_eq!((r.start, r.blocks, r.end()), (2 * 21 * 2048, 21 * 2048, 63 * 2048));
        assert_eq!(LbaRange::of(nsze, 9, 4, 4), None);
        assert_eq!(LbaRange::of(nsze, 9, 0, 0), None);
        assert_eq!(LbaRange::of(nsze, 9, 65, 0), None, "less than 1 MiB per core");
        assert_eq!(LbaRange::of(u64::MAX, 12, 1, 0).map(|r| r.blocks % 256), Some(0), "no overflow");
        assert_eq!(LbaRange::of(1 << 20, 21, 1, 0), None);
    }

    #[test]
    fn absolute_refuses_outside_the_range() {
        let r = LbaRange { start: 1000, blocks: 100 };
        assert_eq!(r.absolute(0, 100), Ok(1000));
        assert_eq!(r.absolute(99, 1), Ok(1099));
        assert_eq!(r.absolute(99, 2), Err(OutOfRange { lba: 99, blocks: 2, size: 100 }));
        assert_eq!(r.absolute(100, 1), Err(OutOfRange { lba: 100, blocks: 1, size: 100 }));
        assert_eq!(r.absolute(0, 0), Err(OutOfRange { lba: 0, blocks: 0, size: 100 }));
        assert_eq!(r.absolute(u64::MAX, 2), Err(OutOfRange { lba: u64::MAX, blocks: 2, size: 100 }), "no overflow");
    }

    #[test]
    fn max_blocks_per_command() {
        // QEMU's MDTS 7: 128 pages = 512 KiB.
        assert_eq!(max_blocks(Some(512 << 10), 9), 1024);
        assert_eq!(max_blocks(Some(512 << 10), 12), 128);
        // No limit: one list page (513 pages), rounded to what NLB allows.
        assert_eq!(max_blocks(None, 12), 513);
        assert_eq!(max_blocks(None, 9), 513 * 8);
        assert_eq!(max_blocks(Some(1 << 40), 9), 513 * 8);
        assert_eq!(max_blocks(Some(4096), 9), 8);
        assert_eq!(max_blocks(Some(6000), 9), 8, "rounded down to whole pages");
        assert_eq!(max_blocks(Some(1), 9), 8, "at least a page");
    }

    #[test]
    fn split_covers_the_transfer_in_order() {
        let chunks: [Chunk; 3] = {
            let mut s = split(10, 2500, 1024, 9);
            [s.next().unwrap(), s.next().unwrap(), s.next().unwrap()]
        };
        assert_eq!(chunks[0], Chunk { lba: 10, blocks: 1024, byte_offset: 0 });
        assert_eq!(chunks[1], Chunk { lba: 1034, blocks: 1024, byte_offset: 512 << 10 });
        assert_eq!(chunks[2], Chunk { lba: 2058, blocks: 452, byte_offset: 1 << 20 });
        assert_eq!(chunks[2].first_page(), (256, 0));
        assert_eq!(split(10, 2500, 1024, 9).count(), 3);
        assert_eq!(split(0, 0, 8, 9).next(), None);
        assert_eq!(split(0, 3, 0, 9).count(), 3, "max 0 is taken as 1");
        assert_eq!(split(0, 3, 0, 9).size_hint(), (3, Some(3)));
    }

    #[test]
    fn tracker_lifecycle() {
        let mut t = Tracker::<4>::new(3).unwrap();
        assert!(Tracker::<4>::new(0).is_none() && Tracker::<4>::new(5).is_none());
        let a = t.alloc().unwrap();
        let b = t.alloc().unwrap();
        let c = t.alloc().unwrap();
        assert_eq!((a, b, c), (0, 1, 2));
        assert_eq!(t.alloc(), Err(TrackError::Full));
        assert!(t.is_full());
        t.submit(a).unwrap();
        t.submit(b).unwrap();
        t.cancel(c).unwrap();
        assert_eq!((t.taken(), t.in_flight()), (2, 2));
        assert_eq!(t.complete(c), Err(TrackError::State { cid: c, state: CidState::Free }), "not in flight");
        assert_eq!(t.complete(3), Err(TrackError::NoSuchCid(3)), "past the limit");
        t.complete(b).unwrap();
        assert_eq!(t.complete(b), Err(TrackError::State { cid: b, state: CidState::Done }), "twice");
        assert_eq!(t.in_state(CidState::InFlight).collect::<std::vec::Vec<_>>(), [a]);
        assert_eq!(t.release(a), Err(TrackError::State { cid: a, state: CidState::InFlight }));
        t.release(b).unwrap();
        assert_eq!(t.alloc(), Ok(b), "last freed first");
        assert_eq!(t.state(b), Some(CidState::Reserved));
        assert_eq!(t.state(3), None);
    }
}
