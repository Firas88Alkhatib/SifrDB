//! Property tests of the I/O logic: PRPs against an independent walker written after QEMU's `nvme_map_prp`
//! (hw/nvme/ctrl.c: PRP1 up to its page end, then PRP2 as a page when one page is left, else as a list read from
//! guest memory, every list entry page aligned), the MDTS split, the per-core LBA ranges, and the command identifier
//! tracker against a model.

use std::collections::{BTreeMap, HashMap};

use nvme_core::{
    cmd::MAX_BLOCKS,
    io::{self, CidState, LbaRange, TrackError, Tracker},
    prp::{self, PAGE, PrpError},
};
use proptest::prelude::*;

/// QEMU's `nvme_map_prp` for a 4 KiB page, reading list entries from `memory` (address → 8 little-endian bytes):
/// returns the (address, length) segments the device would transfer, or the status it would fail with.
fn walk(prp1: u64, prp2: u64, len: u64, memory: &HashMap<u64, [u8; 8]>) -> Result<Vec<(u64, u64)>, &'static str> {
    let mut out = Vec::new();
    let first = (PAGE - prp1 % PAGE).min(len);
    out.push((prp1, first));
    let mut len = len - first;
    if len == 0 {
        return Ok(out);
    }
    if len > PAGE {
        let nents = (PAGE - (prp2 & (PAGE - 1))) >> 3;
        let mut i = 0;
        while len != 0 {
            if i == nents {
                return Err("chained list");
            }
            let at = prp2 + i * 8;
            let entry = u64::from_le_bytes(*memory.get(&at).ok_or("list entry outside memory")?);
            if entry & (PAGE - 1) != 0 {
                return Err("Invalid PRP Offset");
            }
            let n = len.min(PAGE);
            out.push((entry, n));
            len -= n;
            i += 1;
        }
    } else {
        if prp2 & (PAGE - 1) != 0 {
            return Err("Invalid PRP Offset (PRP2)");
        }
        out.push((prp2, len));
    }
    Ok(out)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1024, ..ProptestConfig::default() })]

    /// For every offset (dword aligned) and length up to a full list: the device's walk visits exactly the given pages
    /// in order, the first from the offset, together exactly `len` bytes, and the list is used only above two pages.
    #[test]
    fn prps_describe_exactly_the_given_pages(
        offset in (0u32..1024).prop_map(|o| o * 4),
        len in 1u64..=(prp::MAX_PAGES as u64 - 1) * PAGE,
        seed in any::<u64>(),
        list_page in 1u64..1 << 20,
    ) {
        let needed = prp::pages_spanned(offset, len);
        prop_assume!(needed <= prp::MAX_PAGES as u64);
        // Distinct, scattered pages (not in order: a PRP list need not be ascending).
        let pages: Vec<u64> = (0..needed).map(|i| ((i.wrapping_mul(0x9E37) ^ seed) % (1 << 24) + (1 << 25) + i * (1 << 25)) * PAGE).collect();
        let list_phys = list_page * PAGE;
        let mut list = vec![0u8; PAGE as usize];
        let p = prp::build(&pages, offset, len, Some((list_phys, &mut list))).unwrap();
        prop_assert_eq!(p.list_entries, if needed > 2 { needed as usize - 1 } else { 0 });
        let memory: HashMap<u64, [u8; 8]> =
            list.chunks(8).enumerate().map(|(i, c)| (list_phys + 8 * i as u64, c.try_into().unwrap())).collect();
        let segments = walk(p.prp1, p.prp2, len, &memory).unwrap();
        prop_assert_eq!(segments.len() as u64, needed);
        prop_assert_eq!(segments.iter().map(|s| s.1).sum::<u64>(), len);
        prop_assert_eq!(segments[0].0, pages[0] + u64::from(offset));
        for (i, (seg, page)) in segments.iter().zip(&pages).enumerate().skip(1) {
            prop_assert_eq!(seg.0, *page, "page {}", i);
        }
        if needed <= 2 {
            prop_assert!(list.iter().all(|&b| b == 0), "the list was written for {} pages", needed);
        }
    }

    /// The wrong number of pages, a misaligned page or a missing list are refused, never a pointer the device would
    /// read differently.
    #[test]
    fn prp_refusals(len in 1u64..64 * PAGE, extra in prop::bool::ANY) {
        let needed = prp::pages_spanned(0, len) as usize;
        let mut pages: Vec<u64> = (1..=needed as u64).map(|i| i * PAGE).collect();
        if extra {
            pages.push(0x9999 * PAGE);
            let r = prp::build(&pages, 0, len, None);
            prop_assert_eq!(r, Err(PrpError::Pages { needed: needed as u64, given: needed + 1 }));
        } else if needed > 2 {
            prop_assert_eq!(prp::build(&pages, 0, len, None), Err(PrpError::NoList));
        } else {
            pages[needed - 1] += 8;
            let r = prp::build(&pages, 0, len, None);
            let misaligned = matches!(r, Err(PrpError::PageMisaligned { .. }));
            prop_assert!(misaligned, "{:?}", r);
        }
    }

    /// The chunks cover the transfer exactly, in order, each within the limit and the NLB field, and every chunk but
    /// the first starts on a page of the caller's buffer at offset 0 (the PRP rules need that for its pages).
    #[test]
    fn split_covers_exactly(
        lba in 0u64..1 << 40,
        blocks in 1u64..200_000,
        mdts in prop::option::of(0u8..12),
        lbads in 9u8..=12,
    ) {
        let max = io::max_blocks(mdts.map(|m| PAGE << m), lbads);
        prop_assert!((1..=MAX_BLOCKS).contains(&max));
        prop_assert!(u64::from(max) << lbads <= prp::MAX_PAGES as u64 * PAGE);
        if let Some(m) = mdts {
            prop_assert!(u64::from(max) << lbads <= PAGE << m, "over MDTS");
        }
        let mut next = lba;
        let mut bytes = 0;
        let mut n = 0;
        for c in io::split(lba, blocks, max, lbads) {
            prop_assert_eq!(c.lba, next);
            prop_assert!(c.blocks >= 1 && c.blocks <= max);
            prop_assert_eq!(c.byte_offset, bytes);
            prop_assert_eq!(c.first_page().1, 0);
            next += u64::from(c.blocks);
            bytes += c.bytes(lbads);
            n += 1;
        }
        prop_assert_eq!(next, lba + blocks);
        prop_assert_eq!(n, blocks.div_ceil(u64::from(max)));
    }

    /// Ranges are disjoint, ascending, equal, 1 MiB aligned in bytes, inside the namespace, and leave less than one
    /// MiB per core unused.
    #[test]
    fn ranges_partition_the_namespace(nsze in 1u64..1 << 44, lbads in 9u8..=12, count in 1u32..=256) {
        let ranges: Vec<Option<LbaRange>> = (0..count).map(|i| LbaRange::of(nsze, lbads, count, i)).collect();
        let mib = (1u64 << 20) >> lbads;
        if nsze / mib < u64::from(count) {
            prop_assert!(ranges.iter().all(Option::is_none));
            return Ok(());
        }
        let ranges: Vec<LbaRange> = ranges.into_iter().map(Option::unwrap).collect();
        for (i, r) in ranges.iter().enumerate() {
            prop_assert_eq!(r.blocks, ranges[0].blocks);
            prop_assert!(r.blocks > 0 && r.blocks % mib == 0 && r.start % mib == 0);
            prop_assert_eq!(r.start, i as u64 * r.blocks);
        }
        let end = ranges.last().unwrap().end();
        prop_assert!(end <= nsze);
        prop_assert!(nsze - end < mib * u64::from(count), "{} blocks unused", nsze - end);
        // `absolute` maps exactly the range.
        let r = ranges[ranges.len() - 1];
        prop_assert_eq!(r.absolute(r.blocks - 1, 1), Ok(r.end() - 1));
        prop_assert!(r.absolute(r.blocks, 1).is_err());
    }

    /// The tracker against a model: identifiers unique while taken, at most `limit` taken, every transition allowed
    /// exactly from its state, counts consistent.
    #[test]
    fn tracker_matches_a_model(limit in 1usize..=64, ops in prop::collection::vec((0u8..5, any::<u16>()), 1..2000)) {
        let mut t = Tracker::<64>::new(limit).unwrap();
        let mut model: BTreeMap<u16, CidState> = BTreeMap::new();
        for (op, pick) in ops {
            let taken: Vec<u16> = model.keys().copied().collect();
            let cid = if taken.is_empty() || pick % 8 == 0 {
                pick % 70
            } else {
                taken[usize::from(pick) % taken.len()]
            };
            let state = model.get(&cid).copied().unwrap_or(CidState::Free);
            let in_range = usize::from(cid) < limit;
            match op {
                0 => match t.alloc() {
                    Ok(c) => {
                        prop_assert!(!model.contains_key(&c), "identifier {} handed out twice", c);
                        prop_assert!(usize::from(c) < limit);
                        model.insert(c, CidState::Reserved);
                    }
                    Err(e) => {
                        prop_assert_eq!(e, TrackError::Full);
                        prop_assert_eq!(model.len(), limit);
                    }
                },
                _ => {
                    let (from, to, r) = match op {
                        1 => (CidState::Reserved, CidState::InFlight, t.submit(cid)),
                        2 => (CidState::Reserved, CidState::Free, t.cancel(cid)),
                        3 => (CidState::InFlight, CidState::Done, t.complete(cid)),
                        _ => (CidState::Done, CidState::Free, t.release(cid)),
                    };
                    if !in_range {
                        prop_assert_eq!(r, Err(TrackError::NoSuchCid(cid)));
                    } else if state == from {
                        prop_assert_eq!(r, Ok(()));
                        if to == CidState::Free { model.remove(&cid); } else { model.insert(cid, to); }
                    } else {
                        prop_assert_eq!(r, Err(TrackError::State { cid, state }));
                    }
                }
            }
            prop_assert_eq!(t.taken(), model.len());
            prop_assert_eq!(t.in_flight(), model.values().filter(|&&s| s == CidState::InFlight).count());
            prop_assert_eq!(t.is_full(), model.len() == limit);
        }
        let flying: Vec<u16> = t.in_state(CidState::InFlight).collect();
        let expected: Vec<u16> = model.iter().filter(|e| *e.1 == CidState::InFlight).map(|e| *e.0).collect();
        prop_assert_eq!(flying, expected);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Boundaries (roadmap 5.2 hardening)

/// Distinct, page-aligned, descending pages (so a walker that assumed ascending pages would fail).
fn scattered(n: usize) -> Vec<u64> {
    (0..n as u64).map(|i| (0x10_0000 - i * 3) * PAGE).collect()
}

/// Builds the PRPs of `len` bytes at `offset` over `scattered` pages with a list page at `list_phys`, and checks that
/// QEMU's walk reads exactly those pages, in order, `len` bytes in total. Returns the list entries used.
fn build_and_walk(offset: u32, len: u64, list_phys: u64) -> Result<usize, PrpError> {
    let needed = prp::pages_spanned(offset, len) as usize;
    let pages = scattered(needed);
    let mut list = vec![0u8; PAGE as usize];
    let p = prp::build(&pages, offset, len, Some((list_phys, &mut list)))?;
    // The list bytes as the device sees them: the slice starts at `list_phys`.
    let memory: HashMap<u64, [u8; 8]> =
        list.chunks(8).enumerate().map(|(i, c)| (list_phys + 8 * i as u64, c.try_into().unwrap())).collect();
    let segments = walk(p.prp1, p.prp2, len, &memory).expect("QEMU's walk refuses the PRPs");
    assert_eq!(segments.len(), needed, "offset {offset} len {len}");
    assert_eq!(segments.iter().map(|s| s.1).sum::<u64>(), len);
    assert_eq!(segments[0].0, pages[0] + u64::from(offset));
    for (i, seg) in segments.iter().enumerate().skip(1) {
        assert_eq!(seg.0, pages[i], "page {i} of offset {offset} len {len}");
    }
    let used = p.list_entries;
    assert!(list[used * 8..].iter().all(|&b| b == 0), "bytes past the {used} list entries written");
    Ok(used)
}

/// Exactly two pages need no list (PRP2 is the page), three pages need one of two entries; 512 and 513 pages (a list
/// of 511 and of 512 entries: a full page), with and without a PRP1 offset; 514 pages are refused. Every accepted case
/// is walked as QEMU walks it.
#[test]
fn prp_page_count_boundaries() {
    let list = 0x40_0000;
    // Two pages: page-sized halves, and 8 bytes across a boundary.
    assert_eq!(build_and_walk(0, 2 * PAGE, list), Ok(0));
    assert_eq!(build_and_walk(4092, 8, list), Ok(0));
    assert_eq!(build_and_walk(4, 2 * PAGE - 4, list), Ok(0), "offset 4: still two pages");
    // Three pages.
    assert_eq!(build_and_walk(0, 2 * PAGE + 1, list), Ok(2));
    assert_eq!(build_and_walk(4, 2 * PAGE, list), Ok(2), "two pages of data at an offset span three");
    assert_eq!(build_and_walk(4092, PAGE + 8, list), Ok(2));
    // 512 and 513 pages.
    assert_eq!(build_and_walk(0, 512 * PAGE, list), Ok(511));
    assert_eq!(build_and_walk(0, 513 * PAGE, list), Ok(512));
    assert_eq!(build_and_walk(512, 512 * PAGE, list), Ok(512), "an offset adds the 513th page");
    assert_eq!(build_and_walk(4092, 512 * PAGE + 4, list), Ok(512));
    // 514 pages: more than one list page describes.
    let pages = scattered(514);
    let mut l = vec![0u8; PAGE as usize];
    assert_eq!(prp::build(&pages, 0, 513 * PAGE + 1, Some((list, &mut l))), Err(PrpError::TooManyPages(514)));
    assert_eq!(prp::build(&pages[..513], 4, 513 * PAGE, Some((list, &mut l))), Err(PrpError::TooManyPages(514)));
    assert!(l.iter().all(|&b| b == 0), "a refused build wrote the list");
}

/// A list page at a (qword aligned) offset has room up to its page end only: exactly enough room is accepted and
/// walked the same way by QEMU; one entry less is refused (the device would read past the page as a chain pointer).
#[test]
fn prp_list_room_at_an_offset() {
    for entries in [2usize, 3, 100, 511, 512] {
        let len = entries as u64 * PAGE + PAGE;
        let fits = 0x40_0000 + PAGE - 8 * entries as u64;
        assert_eq!(build_and_walk(0, len, fits), Ok(entries), "{entries} entries ending at the page end");
        let pages = scattered(entries + 1);
        let mut l = vec![0u8; PAGE as usize];
        assert_eq!(prp::build(&pages, 0, len, Some((fits + 8, &mut l))), Err(PrpError::NoList), "{entries}");
    }
}

/// QEMU's MDTS (7: 512 KiB) in 512-byte blocks: exactly MDTS is one command, MDTS + 1 block is two (the second one
/// block, starting at page 128 offset 0), 2 × MDTS is two, 2 × MDTS + 1 three. Without MDTS and with 4 KiB blocks one
/// full list (513 pages) is one command and 514 pages two.
#[test]
fn split_at_exactly_the_transfer_limit() {
    let max = io::max_blocks(Some(512 << 10), 9);
    assert_eq!(max, 1024);
    let chunks = |blocks: u64, max: u32, lbads: u8| -> Vec<(u64, u32, u64)> {
        io::split(1000, blocks, max, lbads).map(|c| (c.lba, c.blocks, c.byte_offset)).collect()
    };
    assert_eq!(chunks(1024, max, 9), [(1000, 1024, 0)]);
    assert_eq!(chunks(1025, max, 9), [(1000, 1024, 0), (2024, 1, 512 << 10)]);
    assert_eq!(chunks(2048, max, 9), [(1000, 1024, 0), (2024, 1024, 512 << 10)]);
    assert_eq!(chunks(2049, max, 9).len(), 3);
    assert_eq!(chunks(1023, max, 9), [(1000, 1023, 0)]);
    let unlimited = io::max_blocks(None, 12);
    assert_eq!(unlimited as usize, prp::MAX_PAGES);
    assert_eq!(chunks(513, unlimited, 12).len(), 1);
    assert_eq!(chunks(514, unlimited, 12), [(1000, 513, 0), (1513, 1, 513 * PAGE)]);
    // One MDTS of the smallest kind (one page): every chunk is one page.
    let one = io::max_blocks(Some(PAGE), 9);
    assert_eq!(chunks(17, one, 9).iter().map(|c| c.1).collect::<Vec<_>>(), [8, 8, 1]);
}

/// What the kernel's `Io` does with a split request (`drivers/nvme/io.rs`, `Io::step`): chunk `k` takes the caller's
/// pages from `pages_for(done)` on, `pages_for(chunk.blocks)` of them, at offset 0. Checked against the split and
/// QEMU's walk: every chunk's PRPs are accepted, its pages are the right slice of the caller's buffer, and the chunks
/// together move every byte of the buffer exactly once, in order.
#[test]
fn split_chunks_map_onto_the_callers_pages() {
    fn pages_for(block_size: u64, blocks: u64) -> u64 {
        (blocks * block_size).div_ceil(PAGE)
    }
    let mut cases = 0;
    for lbads in [9u8, 10, 11, 12] {
        for mdts in [None, Some(0u8), Some(1), Some(5), Some(7)] {
            let max = io::max_blocks(mdts.map(|m| PAGE << m), lbads);
            for blocks in [1u64, 7, 8, 9, 1023, 1024, 1025, 4104, 4105, 9000] {
                let bs = 1u64 << lbads;
                let total = pages_for(bs, blocks) as usize;
                let buffer = scattered(total);
                let mut done = 0u64;
                let mut covered = 0u64;
                let mut next_page = 0usize;
                for c in io::split(0, blocks, max, lbads) {
                    let first = pages_for(bs, done) as usize;
                    let n = pages_for(bs, u64::from(c.blocks)) as usize;
                    assert_eq!(first, c.first_page().0, "lbads {lbads} mdts {mdts:?} blocks {blocks}");
                    assert_eq!(first, next_page, "a page skipped or shared between chunks");
                    assert!(first + n <= total && n <= prp::MAX_PAGES);
                    let bytes = c.bytes(lbads);
                    let list_phys = 0x7_0000_0000;
                    let mut list = vec![0u8; PAGE as usize];
                    let p = prp::build(&buffer[first..first + n], 0, bytes, Some((list_phys, &mut list)))
                        .unwrap_or_else(|e| panic!("chunk {c:?}: {e:?}"));
                    let memory: HashMap<u64, [u8; 8]> = list
                        .chunks(8)
                        .enumerate()
                        .map(|(i, b)| (list_phys + 8 * i as u64, b.try_into().unwrap()))
                        .collect();
                    let segments = walk(p.prp1, p.prp2, bytes, &memory).unwrap();
                    for (k, seg) in segments.iter().enumerate() {
                        assert_eq!(seg.0, buffer[first + k]);
                    }
                    covered += bytes;
                    done += u64::from(c.blocks);
                    next_page = first + n;
                }
                assert_eq!((done, covered), (blocks, blocks << lbads));
                assert_eq!(next_page, total);
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 4 * 5 * 10);
}

/// Set Features Number of Queues: what is granted is 1-based per kind and may differ between submission and
/// completion queues; the driver uses the smallest of what it asked and both grants (`Controller::set_queue_count`,
/// re-stated here), so fewer pairs than cores leave the cores past the grant without a queue, and the ranges are cut
/// for the granted count (never for the core count).
#[test]
fn fewer_queues_granted_than_asked() {
    let pairs = |wanted: u32, dw0: u32| {
        let (sq, cq) = io::granted_queues(dw0);
        wanted.min(sq).min(cq)
    };
    assert_eq!(pairs(4, 63 | 63 << 16), 4, "QEMU's 64 pairs for 4 cores");
    assert_eq!(pairs(4, 1 | 5 << 16), 2, "two submission queues granted");
    assert_eq!(pairs(4, 5), 1, "one completion queue granted");
    assert_eq!(pairs(64, 63 | 63 << 16), 64);
    let nsze = (64 << 20) / 512;
    let two: Vec<LbaRange> = (0..2).map(|i| LbaRange::of(nsze, 9, 2, i).unwrap()).collect();
    assert_eq!(two[0], LbaRange { start: 0, blocks: 32 << 11 });
    assert_eq!(two[1].end(), nsze);
    assert_eq!(LbaRange::of(nsze, 9, 2, 2), None, "a third core has no range");
}

/// The 64-queue-pair limit (QEMU's `max_ioqpairs` default and the kernel's 64-bit installed mask): 64 ranges of a
/// 64 MiB namespace are 1 MiB each and end exactly at the namespace end, a 65th core gets none; queue 64's commands
/// and doorbells encode correctly.
#[test]
fn sixty_four_queue_pairs() {
    use nvme_core::{cmd::Command, regs::Cap};
    let nsze = (64 << 20) / 512;
    let ranges: Vec<LbaRange> = (0..64).map(|i| LbaRange::of(nsze, 9, 64, i).unwrap()).collect();
    assert!(ranges.iter().all(|r| r.blocks == 2048));
    assert!(ranges.windows(2).all(|w| w[0].end() == w[1].start));
    assert_eq!(ranges[63].end(), nsze);
    assert_eq!(LbaRange::of(nsze, 9, 65, 0), None);
    let q = Command::set_queue_count(64, 64).unwrap();
    assert_eq!(q.dw[11], 63 | 63 << 16);
    let cq = Command::create_io_cq(64, 64, 0x1000).unwrap();
    assert_eq!(cq.dw[10], 64 | 63 << 16);
    let sq = Command::create_io_sq(64, 64, 0x2000, 64).unwrap();
    assert_eq!((sq.dw[10], sq.dw[11]), (64 | 63 << 16, 1 | 64 << 16));
    let cap = Cap(0x7FF);
    assert_eq!((cap.sq_tail_doorbell(64), cap.cq_head_doorbell(64)), (0x1200, 0x1204));
    // QEMU's BAR0 is 16 KiB: even with DSTRD 3 queue 64's doorbells are inside it.
    assert_eq!(Cap(0x7FF | 3 << 32).cq_head_doorbell(64), 0x1000 + 129 * 32);
    assert!(Cap(0x7FF | 3 << 32).cq_head_doorbell(64) + 4 <= 0x4000);
}

/// Many more commands than identifiers, completed in a scrambled order and collected late: identifiers wrap and are
/// reused thousands of times, yet none is handed out while its command is in flight or not yet collected, and every
/// identifier of the queue takes part.
#[test]
fn command_identifiers_are_reused_but_never_while_taken() {
    let limit = 63;
    let mut t = Tracker::<64>::new(limit).unwrap();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut flying: Vec<u16> = Vec::new();
    let mut done: Vec<u16> = Vec::new();
    let mut used = [0u32; 64];
    let mut issued = 0u64;
    let mut fulls = 0u64;
    while issued < 200_000 {
        match rand() % 4 {
            0 | 1 => match t.alloc() {
                Ok(cid) => {
                    assert!(!flying.contains(&cid) && !done.contains(&cid), "cid {cid} handed out while taken");
                    t.submit(cid).unwrap();
                    flying.push(cid);
                    used[usize::from(cid)] += 1;
                    issued += 1;
                }
                Err(e) => {
                    assert_eq!(e, TrackError::Full);
                    assert_eq!(flying.len() + done.len(), limit);
                    fulls += 1;
                }
            },
            2 if !flying.is_empty() => {
                let cid = flying.swap_remove(rand() as usize % flying.len());
                t.complete(cid).unwrap();
                done.push(cid);
            }
            _ if !done.is_empty() => {
                let cid = done.swap_remove(rand() as usize % done.len());
                t.release(cid).unwrap();
            }
            _ => {}
        }
        assert_eq!(t.in_flight(), flying.len());
        assert_eq!(t.taken(), flying.len() + done.len());
    }
    assert!(fulls > 0, "the tracker never filled");
    assert!(used[..limit].iter().all(|&n| n > 100), "some identifiers were never reused: {used:?}");
    assert_eq!(used[limit], 0, "identifier {limit} is past the limit");
}

/// A controller for the tracker + rings test: fetches entries in order, completes fetched commands in any order, and
/// reports its fetch position as the SQ head (QEMU's `nvme_post_cqes`).
struct Ctrl {
    sq_head: u32,
    entries: u32,
    fetched: Vec<u16>,
    cq: Vec<[u32; 4]>,
    cq_tail: u32,
    phase: bool,
    unread: u32,
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// The driver's composition (`IoQueue::submit`, `poll`): a command identifier from a tracker of
    /// `min(entries − 1, 64)` is always followed by a successful SQ push (the queue can never be full when the tracker
    /// gave an identifier), the controller never sees two commands with the same identifier in flight, the completion
    /// queue (same size) never overflows, and every command completes exactly once with its own identifier, over many
    /// wraps of both rings and phase inversions.
    #[test]
    fn tracker_bounds_the_rings(entries in 2u32..=70, ops in prop::collection::vec((0u8..4, any::<usize>()), 1..3000)) {
        use nvme_core::{
            cqe::{Completion, Status},
            ring::{CqRing, SqRing},
        };
        let limit = (entries as usize - 1).min(64);
        let mut t = Tracker::<64>::new(limit).unwrap();
        let mut sq = SqRing::new(entries).unwrap();
        let mut cq = CqRing::new(entries).unwrap();
        let mut sq_mem = vec![u16::MAX; entries as usize];
        let mut tail_published = 0u16;
        let mut dev = Ctrl {
            sq_head: 0,
            entries,
            fetched: Vec::new(),
            cq: vec![[0; 4]; entries as usize],
            cq_tail: 0,
            phase: true,
            unread: 0,
        };
        let mut done: Vec<u16> = Vec::new();
        let mut completed = 0u64;
        let mut submitted = 0u64;
        for (op, arg) in ops {
            match op {
                0 => {
                    if let Ok(cid) = t.alloc() {
                        let slot = sq.push();
                        prop_assert!(slot.is_ok(), "SQ full with a free identifier ({} entries)", entries);
                        sq_mem[slot.unwrap() as usize] = cid;
                        t.submit(cid).unwrap();
                        submitted += 1;
                        if arg % 3 == 0 {
                            tail_published = sq.tail();
                        }
                    }
                }
                1 => {
                    // The device fetches up to the published tail.
                    while dev.sq_head != u32::from(tail_published) {
                        let cid = sq_mem[dev.sq_head as usize];
                        prop_assert!(!dev.fetched.contains(&cid), "cid {} twice in flight on the device", cid);
                        dev.fetched.push(cid);
                        dev.sq_head = (dev.sq_head + 1) % dev.entries;
                    }
                    if !dev.fetched.is_empty() {
                        prop_assert!(dev.unread < entries - 1, "the completion queue would overflow");
                        let cid = dev.fetched.swap_remove(arg % dev.fetched.len());
                        let c = Completion {
                            result: 0,
                            dw1: 0,
                            sq_head: dev.sq_head as u16,
                            sq_id: 1,
                            cid,
                            phase: dev.phase,
                            status: Status::SUCCESS,
                        };
                        dev.cq[dev.cq_tail as usize] = c.to_dwords();
                        dev.unread += 1;
                        dev.cq_tail += 1;
                        if dev.cq_tail == entries {
                            dev.cq_tail = 0;
                            dev.phase = !dev.phase;
                        }
                    }
                }
                2 => loop {
                    let dw = dev.cq[usize::from(cq.head())];
                    if !cq.is_new(dw[3]) {
                        break;
                    }
                    let c = Completion::from_dwords(dw);
                    prop_assert_eq!(t.complete(c.cid), Ok(()));
                    prop_assert!(sq.set_head(c.sq_head).is_ok());
                    cq.advance();
                    dev.unread -= 1;
                    completed += 1;
                    done.push(c.cid);
                },
                _ => {
                    if !done.is_empty() {
                        let cid = done.swap_remove(arg % done.len());
                        t.release(cid).unwrap();
                    }
                }
            }
            prop_assert!(t.taken() <= limit);
        }
        prop_assert!(completed <= submitted);
        prop_assert_eq!(t.in_flight() as u64, submitted - completed);
    }

    /// Ranges for namespaces of any size (also near `u64::MAX`) and odd core counts: disjoint, aligned to 1 MiB, in
    /// bounds, and the same for every index.
    #[test]
    fn ranges_of_odd_shapes(
        nsze in prop_oneof![1u64..1 << 20, (1u64 << 20)..1 << 50, (u64::MAX - (1 << 30))..=u64::MAX],
        lbads in 9u8..=12,
        count in prop_oneof![1u32..=7, Just(63u32), Just(64u32), Just(65u32), 1u32..=4096],
    ) {
        let mib = (1u64 << 20) >> lbads;
        let mut prev_end = 0u64;
        for i in 0..count {
            let Some(r) = LbaRange::of(nsze, lbads, count, i) else {
                prop_assert!(nsze / mib < u64::from(count), "no range though the namespace has room");
                return Ok(());
            };
            prop_assert!(r.blocks > 0 && r.start % mib == 0 && r.blocks % mib == 0);
            prop_assert_eq!(r.start, prev_end, "ranges not adjacent and ascending");
            prop_assert!(r.end() <= nsze);
            prev_end = r.end();
        }
        prop_assert!(nsze - prev_end < mib * u64::from(count));
    }
}
