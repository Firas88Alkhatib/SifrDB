//! Single-threaded unit tests, a cross-thread remote-free test and a proptest model check. Run under miri too (`cargo
//! miri test -p dma-pool`); proptest is skipped there (too slow, and it persists failures to files, which miri's
//! isolation forbids).

extern crate std;

use std::{collections::BTreeSet, thread, vec, vec::Vec};

use crate::{
    AllocError, BufId, CHUNK_SIZE, INDEX_BITS, InitError, Local, MAX_BUFFERS, MAX_CORES, PAGE_SIZE, Shared, SizeClass,
    State, crosses_page,
    sync::{AtomicU8, AtomicU32, AtomicU64},
};

/// The metadata arrays of one pool, as the kernel would allocate them (zeroed).
struct Meta {
    links: Vec<AtomicU32>,
    chunks: Vec<AtomicU64>,
    states: Vec<AtomicU8>,
    free: Vec<u32>,
}

impl Meta {
    fn new(class: SizeClass, max_chunks: usize) -> Meta {
        let buffers = max_chunks * class.per_chunk();
        Meta {
            links: (0..buffers).map(|_| AtomicU32::new(0)).collect(),
            chunks: (0..max_chunks).map(|_| AtomicU64::new(0)).collect(),
            states: (0..buffers).map(|_| AtomicU8::new(0)).collect(),
            free: vec![0; buffers],
        }
    }

    fn shared(&self, class: SizeClass) -> Shared<'_> {
        Shared::new(class, &self.links, &self.chunks, &self.states).expect("valid metadata")
    }
}

/// A `grow` that hands out consecutive fake 2 MiB-aligned chunks starting at 1 GiB and counts its calls.
struct Chunks {
    next: u64,
    calls: usize,
}

impl Chunks {
    fn new() -> Chunks {
        Chunks { next: 1 << 30, calls: 0 }
    }

    fn grow(&mut self) -> impl FnOnce() -> Option<u64> + '_ {
        || {
            self.calls += 1;
            let base = self.next;
            self.next += CHUNK_SIZE as u64;
            Some(base)
        }
    }
}

#[test]
fn size_classes() {
    assert_eq!(SizeClass::Packet.size(), 2048);
    assert_eq!(SizeClass::Block.size(), 4096);
    assert_eq!(SizeClass::Packet.per_chunk(), 1024);
    assert_eq!(SizeClass::Block.per_chunk(), 512);
    // A 1514-byte frame plus the 12-byte virtio-net header fits a packet buffer.
    assert!(1514 + 12 <= SizeClass::Packet.size());
    assert_eq!(SizeClass::for_len(0), Some(SizeClass::Packet));
    assert_eq!(SizeClass::for_len(2048), Some(SizeClass::Packet));
    assert_eq!(SizeClass::for_len(2049), Some(SizeClass::Block));
    assert_eq!(SizeClass::for_len(4096), Some(SizeClass::Block));
    assert_eq!(SizeClass::for_len(4097), None);
    for (i, class) in SizeClass::ALL.iter().enumerate() {
        assert_eq!(SizeClass::from_index(i), Some(*class));
    }
    assert_eq!(SizeClass::from_index(SizeClass::COUNT), None);
}

#[test]
fn crosses_page_boundaries() {
    assert!(!crosses_page(0, 1));
    assert!(!crosses_page(0, PAGE_SIZE));
    assert!(crosses_page(0, PAGE_SIZE + 1));
    assert!(!crosses_page(2048, 2048));
    assert!(crosses_page(2049, 2048));
    assert!(crosses_page(PAGE_SIZE - 1, 2));
    assert!(!crosses_page(PAGE_SIZE, 1));
}

/// Every slot of every class: aligned to its size, inside the chunk, disjoint from its neighbours, and inside one page
/// for classes up to a page.
#[test]
fn carving_rules_hold_for_every_slot() {
    for class in SizeClass::ALL {
        let mut end = 0;
        for slot in 0..class.per_chunk() {
            let offset = class.slot_offset(slot);
            assert_eq!(offset, end, "{class:?} slot {slot} is not right after the previous one");
            assert!(offset.is_multiple_of(class.size()));
            assert!(offset + class.size() <= CHUNK_SIZE);
            if class.size() <= PAGE_SIZE {
                assert!(!crosses_page(offset, class.size()), "{class:?} slot {slot} crosses a page");
            } else {
                assert!(offset.is_multiple_of(PAGE_SIZE));
            }
            end = offset + class.size();
        }
        assert_eq!(end, CHUNK_SIZE, "{class:?} does not fill its chunk");
    }
}

#[test]
fn buf_id_round_trips_and_rejects_out_of_range() {
    for core in [0, 1, 2, 77, MAX_CORES - 1] {
        for class in SizeClass::ALL {
            for index in [0, 1, 1023, (MAX_BUFFERS - 1) as u32] {
                let id = BufId::new(core, class, index).expect("in range");
                assert_eq!((id.core(), id.class(), id.index()), (core, class, index));
                assert_eq!(BufId::from_bits(id.to_bits()), Some(id));
            }
        }
    }
    assert_eq!(BufId::new(MAX_CORES, SizeClass::Packet, 0), None);
    assert_eq!(BufId::new(0, SizeClass::Block, MAX_BUFFERS as u32), None);
    // Classes 2 and 3 do not exist.
    assert_eq!(BufId::from_bits(2 << INDEX_BITS), None);
    assert_eq!(BufId::from_bits(3 << INDEX_BITS), None);
    // Distinct inputs give distinct ids.
    let a = BufId::new(1, SizeClass::Packet, 5).unwrap();
    let b = BufId::new(1, SizeClass::Block, 5).unwrap();
    let c = BufId::new(2, SizeClass::Packet, 5).unwrap();
    assert!(a != b && a != c && b != c);
}

/// The bit layout is part of the contract (a device descriptor's cookie carries it): core in bits 31..24, class in
/// 23..22, index in 21..0. Checked with every field at its maximum, so a field that is masked or shifted one bit off
/// changes the bits.
#[test]
fn buf_id_bit_layout_at_the_maxima() {
    let id = BufId::new(MAX_CORES - 1, SizeClass::Block, (MAX_BUFFERS - 1) as u32).expect("in range");
    assert_eq!(id.to_bits(), 0xFF00_0000 | (1 << 22) | 0x003F_FFFF);
    assert_eq!((id.core(), id.class(), id.index()), (255, SizeClass::Block, 0x003F_FFFF));
    let id = BufId::new(MAX_CORES - 1, SizeClass::Packet, 0).unwrap();
    assert_eq!(id.to_bits(), 0xFF00_0000);
    assert_eq!(id.class(), SizeClass::Packet);
    let id = BufId::new(0, SizeClass::Block, 0).unwrap();
    assert_eq!(id.to_bits(), 1 << 22);
    // One past each maximum: refused, never wrapped into a neighbouring field.
    assert_eq!(BufId::new(MAX_CORES, SizeClass::Block, 0), None);
    assert_eq!(BufId::new(0, SizeClass::Packet, MAX_BUFFERS as u32), None);
    assert_eq!(BufId::new(usize::MAX, SizeClass::Packet, u32::MAX), None);
    // All ones: class 3 does not exist.
    assert_eq!(BufId::from_bits(u32::MAX), None);
    assert_eq!(BufId::from_bits(0xFF7F_FFFF).map(|id| (id.core(), id.class())), Some((255, SizeClass::Block)));
}

/// A pool of exactly `MAX_BUFFERS` buffers is accepted, carves its very last buffer (the largest index an id can hold)
/// in the last chunk, then refuses with `Exhausted` without asking for another chunk.
#[cfg(not(miri))]
#[test]
fn a_pool_of_max_buffers_hands_out_the_last_index_then_is_exhausted() {
    let class = SizeClass::Packet;
    let max_chunks = MAX_BUFFERS / class.per_chunk();
    let meta = Meta::new(class, max_chunks);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    assert_eq!(shared.capacity(), MAX_BUFFERS);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    let mut last = None;
    for _ in 0..MAX_BUFFERS {
        last = Some(local.alloc(chunks.grow()).expect("below the cap"));
    }
    let last = last.unwrap();
    assert_eq!(last.index as usize, MAX_BUFFERS - 1);
    assert_eq!(last.phys, (1 << 30) + (max_chunks * CHUNK_SIZE - class.size()) as u64);
    assert_eq!(shared.phys_of(last.index), Some(last.phys));
    assert!(BufId::new(MAX_CORES - 1, class, last.index).is_some(), "the last index does not fit an id");
    assert_eq!(chunks.calls, max_chunks);
    assert_eq!(local.alloc(chunks.grow()), Err(AllocError::Exhausted));
    assert_eq!(chunks.calls, max_chunks, "grew past the cap");
}

/// The remote-written `head` must not share a 128-byte block (the adjacent-line prefetcher's pair) with anything else:
/// `Shared` is 128-byte aligned and a whole number of blocks, so two pools' heads in an array are a block apart.
#[test]
fn shared_parts_are_alone_on_their_128_byte_blocks() {
    assert_eq!(core::mem::align_of::<Shared<'static>>(), 128);
    assert!(core::mem::size_of::<Shared<'static>>().is_multiple_of(128));
    let meta = [Meta::new(SizeClass::Packet, 1), Meta::new(SizeClass::Block, 1)];
    let pair = [meta[0].shared(SizeClass::Packet), meta[1].shared(SizeClass::Block)];
    let (a, b) = (&pair[0] as *const Shared<'_> as usize, &pair[1] as *const Shared<'_> as usize);
    assert!(a.is_multiple_of(128) && b - a >= 128);
}

#[test]
#[should_panic]
fn give_back_of_an_index_outside_the_pool_panics() {
    let meta = Meta::new(SizeClass::Block, 1);
    let shared = meta.shared(SizeClass::Block);
    shared.give_back(SizeClass::Block.per_chunk() as u32);
}

/// At the cap with every buffer out, remote frees turn the next `alloc` from `Exhausted` into success (the slow path
/// reclaims before refusing), and only once they are all taken again does it refuse.
#[test]
fn remote_frees_at_the_cap_end_exhaustion() {
    let class = SizeClass::Block;
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    let bufs: Vec<_> = (0..class.per_chunk()).map(|_| local.alloc(chunks.grow()).unwrap()).collect();
    assert_eq!(local.alloc(chunks.grow()), Err(AllocError::Exhausted));
    shared.give_back(bufs[100].index);
    shared.give_back(bufs[7].index);
    let mut again = [local.alloc(chunks.grow()).unwrap().index, local.alloc(chunks.grow()).unwrap().index];
    again.sort_unstable();
    assert_eq!(again, [bufs[7].index, bufs[100].index]);
    assert_eq!(local.alloc(chunks.grow()), Err(AllocError::Exhausted));
    assert_eq!(chunks.calls, 1);
}

/// The ABA shape, sequentially: a freer reads `head == a` and links its buffer to `a`; before its CAS the owner takes
/// the whole stack (including `a`), reuses `a`, and `a` is freed remotely again, so `head == a` once more and the
/// freer's CAS succeeds against a "different" `a`. With take-all reclaim the freer's link (to `a`, whose own link is
/// now the fresh push's `EMPTY`) is still a valid chain: both buffers come back once each. (The loom model
/// `aba_reuse_while_a_push_is_in_flight` explores the real interleavings.)
#[test]
fn a_push_racing_a_take_all_and_reuse_still_links_a_valid_chain() {
    let class = SizeClass::Block;
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let bufs: Vec<u32> = (0..class.per_chunk()).map(|_| local.alloc(|| Some(0)).unwrap().index).collect();
    let (a, b) = (bufs[0], bufs[1]);
    shared.give_back(a);
    // The freer of `b` reads the head and links (the first half of `give_back`).
    let seen = shared.head.load(core::sync::atomic::Ordering::Relaxed);
    assert_eq!(seen, a);
    shared.links[b as usize].store(seen, core::sync::atomic::Ordering::Relaxed);
    // Owner takes everything and reuses `a`; `a` is freed remotely again.
    assert_eq!(local.reclaim(), 1);
    assert_eq!(local.alloc(|| None).unwrap().index, a);
    shared.give_back(a);
    // The freer's CAS (the second half of `give_back`) succeeds: ABA on the value.
    assert!(
        shared
            .head
            .compare_exchange(seen, b, core::sync::atomic::Ordering::Release, core::sync::atomic::Ordering::Relaxed)
            .is_ok()
    );
    assert_eq!(local.reclaim(), 2, "the chain behind the ABA'd head is wrong");
    let mut back = [local.alloc(|| None).unwrap().index, local.alloc(|| None).unwrap().index];
    back.sort_unstable();
    assert_eq!(back, [a, b]);
    assert_eq!(local.alloc(|| None), Err(AllocError::Exhausted));
}

#[test]
fn bad_metadata_is_refused() {
    let meta = Meta::new(SizeClass::Block, 2);
    assert_eq!(Shared::new(SizeClass::Block, &meta.links, &[], &meta.states).err(), Some(InitError::BadCap));
    assert_eq!(
        Shared::new(SizeClass::Block, &meta.links[1..], &meta.chunks, &meta.states).err(),
        Some(InitError::BadLength)
    );
    assert_eq!(
        Shared::new(SizeClass::Block, &meta.links, &meta.chunks, &meta.states[1..]).err(),
        Some(InitError::BadLength)
    );
    // Packet metadata sized for 2 chunks of blocks is half what 2 chunks of packets need.
    assert_eq!(
        Shared::new(SizeClass::Packet, &meta.links, &meta.chunks, &meta.states).err(),
        Some(InitError::BadLength)
    );
    let shared = meta.shared(SizeClass::Block);
    let mut short = vec![0u32; shared.capacity() - 1];
    assert_eq!(Local::new(&shared, &mut short).err(), Some(InitError::BadLength));
    // More buffers than an id can index.
    let too_many: Vec<AtomicU64> =
        (0..MAX_BUFFERS / SizeClass::Block.per_chunk() + 1).map(|_| AtomicU64::new(0)).collect();
    assert_eq!(Shared::new(SizeClass::Block, &meta.links, &too_many, &meta.states).err(), Some(InitError::BadCap));
}

#[test]
fn a_fresh_chunk_is_handed_out_in_address_order() {
    let meta = Meta::new(SizeClass::Packet, 2);
    let mut free = meta.free.clone();
    let shared = meta.shared(SizeClass::Packet);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    for i in 0..SizeClass::Packet.per_chunk() {
        let buf = local.alloc(chunks.grow()).unwrap();
        assert_eq!(buf.index as usize, i);
        assert_eq!(buf.phys, (1 << 30) + (i * 2048) as u64);
        assert_eq!(shared.phys_of(buf.index), Some(buf.phys));
    }
    assert_eq!(chunks.calls, 1, "one chunk serves its 1024 buffers");
    assert_eq!(local.chunk_count(), 1);
    let next = local.alloc(chunks.grow()).unwrap();
    assert_eq!(chunks.calls, 2);
    assert_eq!(next.index as usize, SizeClass::Packet.per_chunk());
    assert_eq!(next.phys, (1 << 30) + CHUNK_SIZE as u64);
}

#[test]
fn exhaustion_and_lifo_reuse() {
    let class = SizeClass::Block;
    let meta = Meta::new(class, 2);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    let cap = shared.capacity();
    let bufs: Vec<_> = (0..cap).map(|_| local.alloc(chunks.grow()).unwrap()).collect();
    assert_eq!(chunks.calls, 2);
    let unique: BTreeSet<u64> = bufs.iter().map(|b| b.phys).collect();
    assert_eq!(unique.len(), cap, "two live buffers share an address");
    // At the cap: refused, and `grow` is not even asked.
    assert_eq!(local.alloc(chunks.grow()), Err(AllocError::Exhausted));
    assert_eq!(chunks.calls, 2);
    // LIFO: the last freed comes back first.
    local.free(bufs[3].index);
    local.free(bufs[7].index);
    assert_eq!(local.free_count(), 2);
    assert_eq!(local.alloc(chunks.grow()).unwrap(), bufs[7]);
    assert_eq!(local.alloc(chunks.grow()).unwrap(), bufs[3]);
    assert_eq!(local.alloc(chunks.grow()), Err(AllocError::Exhausted));
}

#[test]
fn out_of_chunks_is_not_exhaustion_and_recovers() {
    let class = SizeClass::Packet;
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    assert_eq!(local.alloc(|| None), Err(AllocError::OutOfChunks));
    assert_eq!(local.chunk_count(), 0);
    let buf = local.alloc(|| Some(4 * CHUNK_SIZE as u64)).unwrap();
    assert_eq!(buf.phys, 4 * CHUNK_SIZE as u64);
}

#[test]
fn ensure_carved_grows_to_the_count_and_reports_the_cap_and_a_missing_frame() {
    let class = SizeClass::Block;
    let n = class.per_chunk();
    let meta = Meta::new(class, 3);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    local.ensure_carved(0, || None).unwrap();
    assert_eq!(local.carved(), 0);
    let mut calls = 0;
    let mut grow = || {
        calls += 1;
        Some(calls * CHUNK_SIZE as u64)
    };
    local.ensure_carved(1, &mut grow).unwrap();
    assert_eq!((local.carved(), local.free_count()), (n, n));
    // Buffers in use count as carved: no growth for them.
    let used: Vec<_> = (0..n).map(|_| local.alloc(chunks.grow()).unwrap()).collect();
    local.ensure_carved(n, || None).unwrap();
    local.ensure_carved(n + 1, &mut grow).unwrap();
    assert_eq!((local.carved(), local.free_count()), (2 * n, n));
    assert_eq!(local.ensure_carved(3 * n, || None), Err(AllocError::OutOfChunks));
    assert_eq!(local.carved(), 2 * n);
    assert_eq!(local.ensure_carved(3 * n + 1, &mut grow), Err(AllocError::Exhausted));
    assert_eq!((calls, local.carved()), (3, 3 * n));
    assert_eq!(used.len(), n);
}

/// Growing with remote frees not yet taken back: after a reclaim every index is handed out exactly once.
#[test]
fn ensure_carved_with_remote_frees_outstanding_loses_and_doubles_nothing() {
    let class = SizeClass::Block;
    let n = class.per_chunk();
    let meta = Meta::new(class, 3);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = 0;
    let mut grow = || {
        chunks += 1;
        Some(chunks * CHUNK_SIZE as u64)
    };
    let bufs: Vec<u32> = (0..n).map(|_| local.alloc(&mut grow).unwrap().index).collect();
    let (remote, kept) = bufs.split_at(100);
    remote.iter().for_each(|&i| shared.give_back(i));
    local.ensure_carved(3 * n, &mut grow).unwrap();
    assert_eq!((local.carved(), local.free_count()), (3 * n, 2 * n));
    assert!(!shared.remote_is_empty(), "growing took the remote frees");
    kept.iter().for_each(|&i| local.free(i));
    assert_eq!(local.reclaim(), remote.len());
    let out: BTreeSet<u32> = (0..3 * n).map(|_| local.alloc(|| None).unwrap().index).collect();
    assert_eq!(out, (0..3 * n as u32).collect());
    assert_eq!(local.alloc(|| None), Err(AllocError::Exhausted));
}

#[test]
#[should_panic(expected = "not 2 MiB aligned")]
fn a_misaligned_chunk_panics() {
    let class = SizeClass::Packet;
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let _ = local.alloc(|| Some(4096));
}

#[test]
fn remote_frees_are_reclaimed_before_growing() {
    let class = SizeClass::Block;
    let meta = Meta::new(class, 2);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    let bufs: Vec<_> = (0..class.per_chunk()).map(|_| local.alloc(chunks.grow()).unwrap()).collect();
    assert_eq!(local.free_count(), 0);
    assert!(shared.remote_is_empty());
    for buf in &bufs[..10] {
        shared.give_back(buf.index);
    }
    assert!(!shared.remote_is_empty());
    // The local stack is empty: the next alloc takes the 10 remote frees back instead of carving chunk 2.
    let again = local.alloc(chunks.grow()).unwrap();
    assert_eq!(chunks.calls, 1, "grew although remote frees were waiting");
    assert!(bufs[..10].contains(&again));
    assert_eq!(local.free_count(), 9);
    assert!(shared.remote_is_empty());
    assert_eq!(local.reclaim(), 0);
}

#[test]
fn reclaim_returns_exactly_what_was_given_back() {
    let class = SizeClass::Packet;
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let mut chunks = Chunks::new();
    let bufs: Vec<_> = (0..class.per_chunk()).map(|_| local.alloc(chunks.grow()).unwrap()).collect();
    for buf in bufs.iter().step_by(3) {
        shared.give_back(buf.index);
    }
    let expected = bufs.iter().step_by(3).count();
    assert_eq!(local.reclaim(), expected);
    assert_eq!(local.free_count(), expected);
    let back: BTreeSet<u32> = (0..expected).map(|_| local.alloc(|| None).unwrap().index).collect();
    assert_eq!(back, bufs.iter().step_by(3).map(|b| b.index).collect());
}

#[test]
fn phys_of_rejects_missing_chunks_and_foreign_indices() {
    let class = SizeClass::Packet;
    let meta = Meta::new(class, 2);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    assert_eq!(shared.phys_of(0), None, "no chunk yet");
    let buf = local.alloc(|| Some(0)).unwrap();
    // A chunk at physical 0 is still present.
    assert_eq!(shared.phys_of(buf.index), Some(0));
    assert_eq!(shared.phys_of(1023), Some(1023 * 2048));
    assert_eq!(shared.phys_of(1024), None, "chunk 1 was never added");
    assert_eq!(shared.phys_of(2048), None, "outside the pool");
    assert_eq!(shared.phys_of(u32::MAX), None);
}

#[test]
fn state_transitions() {
    let class = SizeClass::Block;
    let meta = Meta::new(class, 1);
    let shared = meta.shared(class);
    assert_eq!(shared.state(5), Some(State::Free));
    assert_eq!(shared.transition(5, State::Free, State::Live), Ok(()));
    assert_eq!(shared.transition(5, State::Free, State::Live), Err(Some(State::Live)), "double alloc");
    assert_eq!(shared.transition(5, State::Live, State::Lent), Ok(()));
    assert_eq!(shared.transition(5, State::Live, State::Free), Err(Some(State::Lent)), "free while lent");
    assert_eq!(shared.transition(5, State::Lent, State::Live), Ok(()));
    assert_eq!(shared.transition(5, State::Lent, State::Live), Err(Some(State::Live)), "rebuilt twice");
    assert_eq!(shared.transition(5, State::Live, State::Free), Ok(()));
    assert_eq!(shared.transition(5, State::Live, State::Free), Err(Some(State::Free)), "double free");
    assert_eq!(shared.transition(512, State::Free, State::Live), Err(None));
    assert_eq!(shared.state(512), None);
}

#[test]
#[should_panic(expected = "freed twice")]
fn a_double_free_overflows_the_stack_and_panics() {
    let class = SizeClass::Packet;
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let buf = local.alloc(|| Some(0)).unwrap();
    local.free(buf.index);
    // 1024 buffers, 1024 already free: one more cannot fit.
    local.free(buf.index);
}

/// Every other "core" (thread) frees its share of the owner's buffers at once; the owner reclaims them all, exactly,
/// once each.
#[test]
fn concurrent_remote_frees_are_all_returned_once() {
    let class = SizeClass::Packet;
    let threads = 4;
    let per_thread = if cfg!(miri) { 16 } else { 256 };
    let meta = Meta::new(class, 1);
    let mut free = meta.free.clone();
    let shared = meta.shared(class);
    let mut local = Local::new(&shared, &mut free).unwrap();
    let bufs: Vec<u32> = (0..threads * per_thread).map(|_| local.alloc(|| Some(0)).unwrap().index).collect();
    let before = local.free_count();
    thread::scope(|s| {
        for part in bufs.chunks(per_thread) {
            let shared = &shared;
            s.spawn(move || part.iter().for_each(|&i| shared.give_back(i)));
        }
    });
    assert_eq!(local.reclaim(), bufs.len());
    assert_eq!(local.free_count(), before + bufs.len());
    let mut back: Vec<u32> = (0..local.free_count()).map(|_| local.alloc(|| None).unwrap().index).collect();
    back.sort_unstable();
    back.dedup();
    assert_eq!(back.len(), class.per_chunk(), "a buffer came back twice or was lost");
}

#[cfg(not(miri))]
mod model {
    use std::{collections::BTreeMap, vec::Vec};

    use proptest::prelude::*;

    use super::Meta;
    use crate::{AllocError, CHUNK_SIZE, Local, PAGE_SIZE, SizeClass, crosses_page};

    #[derive(Clone, Debug)]
    enum Op {
        Alloc,
        /// Free the n-th live buffer (mod the live count) on the owner.
        FreeLocal(usize),
        /// Free the n-th live buffer from another core.
        FreeRemote(usize),
        Reclaim,
        /// Grow until one chunk more than now is carved (below the cap).
        Ensure,
        /// The next `grow` finds no chunk.
        FailNextGrow,
    }

    fn op() -> impl Strategy<Value = Op> {
        op_weighted(6)
    }

    /// `alloc_weight` against 3 + 3 + 1 + 1 + 1 for the others: 6 keeps the pool partly free, 24 drives it to its cap.
    fn op_weighted(alloc_weight: u32) -> impl Strategy<Value = Op> {
        prop_oneof![
            alloc_weight => Just(Op::Alloc),
            3 => any::<usize>().prop_map(Op::FreeLocal),
            3 => any::<usize>().prop_map(Op::FreeRemote),
            1 => Just(Op::Reclaim),
            1 => Just(Op::Ensure),
            1 => Just(Op::FailNextGrow),
        ]
    }

    proptest! {
        /// Against a model: live buffers never overlap, follow the carving rules, lie in a chunk handed out by `grow`;
        /// an alloc fails only when every carved buffer is live (cap reached: `Exhausted`; below it: a failed `grow`),
        /// and the free + remote + live counts always add up to what was carved.
        #[test]
        fn pool_matches_model(class_index in 0..SizeClass::COUNT, ops in prop::collection::vec(op(), 1..3000)) {
            run_model(class_index, 3, ops, &mut 0)?;
        }

        /// One chunk and mostly allocations: the pool hits its cap (`Exhausted`) and remote frees end it, many times
        /// per case. The case must actually reach the cap (counted), or it says nothing about exhaustion.
        #[test]
        fn pool_matches_model_at_the_cap(
            class_index in 0..SizeClass::COUNT,
            ops in prop::collection::vec(op_weighted(24), 2500..4000),
        ) {
            let mut exhausted = 0;
            run_model(class_index, 1, ops, &mut exhausted)?;
            prop_assert!(exhausted > 0, "the case never reached the cap");
        }
    }

    fn run_model(
        class_index: usize,
        max_chunks: usize,
        ops: Vec<Op>,
        exhausted: &mut usize,
    ) -> Result<(), TestCaseError> {
        {
            let class = SizeClass::from_index(class_index).unwrap();
            let meta = Meta::new(class, max_chunks);
            let mut free = meta.free.clone();
            let shared = meta.shared(class);
            let mut local = Local::new(&shared, &mut free).unwrap();
            let mut live: BTreeMap<u64, u32> = BTreeMap::new();
            let mut chunk_bases: Vec<u64> = Vec::new();
            let mut remote_pending = 0usize;
            let mut fail_grow = false;
            for op in ops {
                match op {
                    Op::Alloc => {
                        // An empty local stack sends `alloc` down the slow path, which takes back every remote free.
                        let slow = local.free_count() == 0;
                        let result = local.alloc(|| {
                            if core::mem::take(&mut fail_grow) {
                                return None;
                            }
                            let base = (chunk_bases.len() as u64 + 7) * CHUNK_SIZE as u64;
                            chunk_bases.push(base);
                            Some(base)
                        });
                        match result {
                            Ok(buf) => {
                                prop_assert!(buf.phys.is_multiple_of(class.size() as u64));
                                let offset = (buf.phys % CHUNK_SIZE as u64) as usize;
                                if class.size() <= PAGE_SIZE {
                                    prop_assert!(!crosses_page(offset, class.size()));
                                }
                                let base = buf.phys - offset as u64;
                                prop_assert!(chunk_bases.contains(&base), "buffer outside every chunk");
                                prop_assert_eq!(shared.phys_of(buf.index), Some(buf.phys));
                                prop_assert!(live.insert(buf.phys, buf.index).is_none(), "handed out twice");
                            }
                            Err(AllocError::Exhausted) => {
                                *exhausted += 1;
                                prop_assert_eq!(local.chunk_count(), max_chunks);
                                prop_assert_eq!(live.len(), local.carved());
                            }
                            Err(AllocError::OutOfChunks) => {
                                prop_assert!(local.chunk_count() < max_chunks);
                                prop_assert_eq!(live.len(), local.carved());
                            }
                        }
                        if slow {
                            remote_pending = 0;
                        }
                    }
                    Op::FreeLocal(n) | Op::FreeRemote(n) if !live.is_empty() => {
                        let phys = *live.keys().nth(n % live.len()).unwrap();
                        let index = live.remove(&phys).unwrap();
                        if matches!(op, Op::FreeLocal(_)) {
                            local.free(index);
                        } else {
                            shared.give_back(index);
                            remote_pending += 1;
                        }
                    }
                    Op::FreeLocal(_) | Op::FreeRemote(_) => {}
                    Op::Reclaim => {
                        prop_assert_eq!(local.reclaim(), remote_pending);
                        remote_pending = 0;
                    }
                    Op::Ensure => {
                        let want = local.carved() + 1;
                        let (chunks, failing) = (local.chunk_count(), fail_grow);
                        let result = local.ensure_carved(want, || {
                            if core::mem::take(&mut fail_grow) {
                                return None;
                            }
                            let base = (chunk_bases.len() as u64 + 7) * CHUNK_SIZE as u64;
                            chunk_bases.push(base);
                            Some(base)
                        });
                        let expected = match (chunks == max_chunks, failing) {
                            (true, _) => Err(AllocError::Exhausted),
                            (false, true) => Err(AllocError::OutOfChunks),
                            (false, false) => Ok(()),
                        };
                        prop_assert_eq!(result, expected);
                        prop_assert_eq!(local.chunk_count(), chunks + usize::from(result.is_ok()));
                    }
                    Op::FailNextGrow => fail_grow = true,
                }
                prop_assert_eq!(local.free_count() + remote_pending + live.len(), local.carved());
                prop_assert_eq!(shared.remote_is_empty(), remote_pending == 0);
            }
        }
        Ok(())
    }
}

/// The head remote freers CAS is alone on the first 128-byte block of `Shared`; everything else (read-only after
/// init) starts on the next one.
#[test]
fn shared_head_is_alone_on_its_block() {
    use core::mem::offset_of;
    assert_eq!(offset_of!(Shared<'static>, head), 0);
    for offset in [
        offset_of!(Shared<'static>, class),
        offset_of!(Shared<'static>, links),
        offset_of!(Shared<'static>, chunks),
        offset_of!(Shared<'static>, states),
    ] {
        assert!(offset >= 128, "a read-only field shares the head's block (offset {offset})");
    }
    assert_eq!(align_of::<Shared<'static>>(), 128);
    assert_eq!(size_of::<Shared<'static>>(), 256);
}
