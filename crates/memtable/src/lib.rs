//! SifrDB's memtable (roadmap 7.1, ADR 0002): one core's newest writes, ordered by key, before they are flushed to an
//! SSTable. A skiplist whose nodes live in a bump arena; one writer (the owning core, ADR 0005), so no atomics and no
//! locks.
//!
//! **Entries.** One entry per key: a value or a tombstone (a delete, kept so it shadows older SSTables), and `seq`, the
//! LSN of the write that set it (`crates/wal`). Writing a key again replaces its value and its `seq`; callers write in
//! LSN order. Keys are ordered by their bytes (`memcmp`, shorter first on a common prefix).
//!
//! **Skiplist.** Towers of up to [`MAX_HEIGHT`] links, p = 1/2 per level (heights from a seeded xorshift). Each link
//! holds the next node's pointer and its key's first 8 bytes (big-endian), so a search step that does not move on is
//! decided without touching the next node; keys are compared in full only on a tie of those bytes.
//!
//! **Arena.** Memory comes from a [`ChunkSource`] (the kernel supplies its own; [`Global`] uses the global allocator)
//! in chunks of [`Config::chunk_size`] bytes, carved by a bump pointer. A part of a write (a node with its key, or a
//! value) larger than a quarter of a chunk gets its own block from the source instead, so a large value wastes no
//! chunk. Nothing is freed before the memtable drops, which returns every chunk and block. A new value that fits the
//! old one's slot is written in place; otherwise it gets a new slot and the old one becomes garbage ([`garbage`]).
//!
//! **Cap.** [`bytes_used`] is what the source handed out, as the source measures it ([`ChunkSource::footprint`]: the
//! kernel heap's rounding). A write that would take it past [`Config::cap`] is refused with [`Error::Full`] and
//! changes nothing: the caller freezes this memtable ([`Memtable::freeze`]) and starts a new one. A write that needs
//! no new memory (it fits the current chunk or its old slot) is never refused. A write that would not fit even an
//! empty memtable with this cap is refused with [`Error::NeverFits`] instead, so a freeze-and-retry loop ends.
//!
//! **Borrowing.** Lookups and iterators borrow the memtable; writes take `&mut self`, so no reference into it can
//! outlive a write in safe code. A [`Frozen`] memtable has no write methods.
//!
//! ```compile_fail
//! use memtable::{Config, Global, Memtable};
//! let mut m = Memtable::new(Config { chunk_size: 4096, cap: 1 << 20, seed: 0 }, Global).unwrap();
//! m.insert(b"k", b"v", 1).unwrap();
//! let v = m.get(b"k");
//! m.insert(b"k", b"w", 2).unwrap(); // `v` still borrows `m`
//! drop(v);
//! ```
//!
//! ```compile_fail
//! use memtable::{Config, Global, Memtable};
//! let mut m = Memtable::new(Config { chunk_size: 4096, cap: 1 << 20, seed: 0 }, Global).unwrap();
//! for (k, _) in m.iter() {
//!     m.delete(k, 2).unwrap(); // the iterator borrows `m`
//! }
//! ```
//!
//! [`garbage`]: Memtable::garbage
//! [`bytes_used`]: Memtable::bytes_used

#![no_std]

extern crate alloc;

#[cfg(test)]
mod tests;

use core::{
    alloc::Layout,
    cmp::Ordering,
    iter::FusedIterator,
    marker::PhantomData,
    ops::{Bound, RangeBounds},
    ptr::{self, NonNull},
    slice,
};

/// Tallest tower. With p = 1/2 per extra level, 24 levels index 2^24 = 16 M entries before searches slow down.
pub const MAX_HEIGHT: usize = 24;

/// Each extra level has probability `1 / 2^LEVEL_BITS`. p = 1/2 rather than LevelDB's 1/4: with the key prefix in
/// each link, a step that stays put costs no cache miss, and p = 1/2 halves the steps that move (measured at 1 M
/// entries: lookups ~25% faster for ~10 bytes more per entry; `tests/bench.rs`).
const LEVEL_BITS: u32 = 1;

/// Smallest [`Config::chunk_size`].
pub const MIN_CHUNK: usize = 256;

/// [`Config::chunk_size`] the kernel will use: a power of two (1 MiB), so the kernel heap's page run adds
/// no rounding.
pub const DEFAULT_CHUNK: usize = 1 << 20;

/// Alignment of chunks (a cache line).
const CHUNK_ALIGN: usize = 64;
/// A chunk starts with the pointer to the previous chunk.
const CHUNK_HDR: usize = size_of::<*mut u8>();
/// A large block starts with the pointer to the previous one, then its layout's size.
const LARGE_HDR: usize = 2 * size_of::<usize>();
/// Alignment of every bump allocation and large block (the node's).
const ALIGN: usize = align_of::<Node>();

/// Where the memtable's memory comes from.
///
/// # Safety
///
/// `alloc` returns `None` or a block of at least `layout.size()` bytes aligned to `layout.align()`, that nothing else
/// uses until it is given back to `free`. The memtable calls `alloc` only with layouts of nonzero size, and `free`
/// only with a block `alloc` returned, with the same layout, once.
pub unsafe trait ChunkSource {
    /// A new block for `layout`, or `None` when there is no memory.
    fn alloc(&mut self, layout: Layout) -> Option<NonNull<u8>>;

    /// Gives back a block.
    ///
    /// # Safety
    ///
    /// `ptr` came from `alloc` on this source with this `layout` and was not freed since.
    unsafe fn free(&mut self, ptr: NonNull<u8>, layout: Layout);

    /// Bytes a block for `layout` really takes (the allocator's rounding included), as charged to the cap.
    fn footprint(&self, layout: Layout) -> usize {
        layout.size()
    }
}

/// The global allocator (`alloc::alloc`), without rounding in [`ChunkSource::footprint`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Global;

// SAFETY: `alloc::alloc::alloc` returns null or a fresh block for the layout (nonzero size, as the trait promises),
// and `free` gives it back with the same layout.
unsafe impl ChunkSource for Global {
    fn alloc(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: the trait's callers pass a layout of nonzero size.
        NonNull::new(unsafe { alloc::alloc::alloc(layout) })
    }

    unsafe fn free(&mut self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: the caller's contract: `ptr` came from `alloc` above with this layout.
        unsafe { alloc::alloc::dealloc(ptr.as_ptr(), layout) }
    }
}

/// A memtable's sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Bytes of each arena chunk: a multiple of 8, at least [`MIN_CHUNK`]. Parts of a write larger than a quarter of
    /// it get their own block.
    pub chunk_size: usize,
    /// Most bytes the memtable takes from its source ([`Memtable::bytes_used`]).
    pub cap: usize,
    /// Seed of the tower heights (any value).
    pub seed: u64,
}

/// A [`Config`] the memtable can't use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// `chunk_size` is below [`MIN_CHUNK`], not a multiple of 8, or too large for a layout.
    ChunkSize,
}

/// Why a write was refused. The memtable is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The write would take [`Memtable::bytes_used`] past the cap: freeze this memtable and write to a new one.
    Full,
    /// The write needs more than the whole cap (its key or value is too large for a memtable of this size): a new
    /// memtable would refuse it too. 7.3 must not retry it; it answers an error (or writes the entry elsewhere).
    NeverFits,
    /// The source had no memory for it.
    OutOfMemory,
    /// The key or the value is longer than `u32::MAX` bytes.
    TooLarge,
}

/// What a key maps to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// The value and the LSN that wrote it.
    Value(&'a [u8], u64),
    /// Deleted (a tombstone) by the write with this LSN.
    Deleted(u64),
}

impl Lookup<'_> {
    /// The LSN of the write.
    pub fn seq(&self) -> u64 {
        match *self {
            Lookup::Value(_, seq) | Lookup::Deleted(seq) => seq,
        }
    }
}

/// A skiplist node, followed in memory by its tower (`height` [`Link`]s, level 0 first) and its key. Its value is
/// elsewhere: right after the key when it was written with the node, else in a slot of its own.
#[repr(C)]
struct Node {
    seq: u64,
    /// `value_cap` bytes; dangling when `value_cap` is 0.
    value: *mut u8,
    value_len: u32,
    value_cap: u32,
    key_len: u32,
    height: u8,
    deleted: bool,
}

const NODE_HDR: usize = size_of::<Node>();
/// A link of a tower: the next node at its level, and that node's key [`prefix`], so a search decides most steps
/// without touching the node (a cache miss) it does not move to.
#[derive(Clone, Copy)]
#[repr(C)]
struct Link {
    next: *mut Node,
    prefix: u64,
}

const NULL_LINK: Link = Link { next: ptr::null_mut(), prefix: 0 };
const LINK: usize = size_of::<Link>();
const _: () = assert!(
    NODE_HDR == 32 && NODE_HDR.is_multiple_of(ALIGN) && LINK.is_multiple_of(ALIGN) && CHUNK_HDR.is_multiple_of(ALIGN)
);
const _: () = assert!(align_of::<Link>() <= ALIGN);
const _: () = assert!(CHUNK_ALIGN >= ALIGN && LARGE_HDR.is_multiple_of(ALIGN) && MAX_HEIGHT <= u8::MAX as usize);

/// The links of `n`'s tower.
///
/// # Safety
///
/// `n` is a live node.
#[inline(always)]
unsafe fn tower(n: *mut Node) -> *mut Link {
    // SAFETY: the tower follows the header inside the node's block.
    unsafe { n.cast::<u8>().add(NODE_HDR).cast() }
}

/// `n`'s key, borrowed for any `'a` the caller vouches for.
///
/// # Safety
///
/// `n` is a live node and stays one, unchanged in its key, for `'a`.
#[inline(always)]
unsafe fn key<'a>(n: *mut Node) -> &'a [u8] {
    // SAFETY: the key follows the tower inside the node's block and is never written after the node is linked.
    unsafe {
        let off = NODE_HDR + (*n).height as usize * LINK;
        slice::from_raw_parts(n.cast::<u8>().add(off), (*n).key_len as usize)
    }
}

/// `n`'s entry, borrowed for `'a`.
///
/// # Safety
///
/// As for [`key`], and the value does not change for `'a`.
#[inline(always)]
unsafe fn lookup<'a>(n: *mut Node) -> Lookup<'a> {
    // SAFETY: `value` holds `value_len <= value_cap` written bytes (or dangles with length 0).
    unsafe {
        if (*n).deleted {
            Lookup::Deleted((*n).seq)
        } else {
            Lookup::Value(slice::from_raw_parts((*n).value, (*n).value_len as usize), (*n).seq)
        }
    }
}

/// The first 8 bytes of `key` as a big-endian integer, zero-padded: `prefix(a) < prefix(b)` implies `a < b`, and
/// `prefix(a) > prefix(b)` implies `a > b` (a zero pad sorts at or below any byte, as a shorter key does).
#[inline(always)]
fn prefix(key: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    let n = key.len().min(8);
    b[..n].copy_from_slice(&key[..n]);
    u64::from_be_bytes(b)
}

/// How the key of the node `link` leads to compares with `target` (whose [`prefix`] is `p`). Reads the node only
/// when the prefixes tie.
///
/// # Safety
///
/// `link.next` is a live node whose prefix is `link.prefix`.
#[inline(always)]
unsafe fn compare(link: Link, p: u64, target: &[u8]) -> Ordering {
    if link.prefix != p {
        return link.prefix.cmp(&p);
    }
    // SAFETY: the caller's; the slice dies before this returns.
    unsafe { key(link.next) }.cmp(target)
}

/// Walks down from `head` (a tower of `height` links) to the last node, at each level, that sorts before `target`
/// (or equal to it, with `or_equal`); calls `at_level(level, tower)` with the tower whose link at `level` leaves
/// that node. Returns the node after it at level 0 (null at the end) and how its key compares with `target`
/// (`Equal` or `Greater`; meaningless with a null node), so the caller need not open the node to find a miss.
///
/// # Safety
///
/// `head` and every node reachable from it are live, and every link's prefix is its node's.
#[inline(always)]
unsafe fn descend(
    head: *mut Link,
    height: usize,
    target: &[u8],
    or_equal: bool,
    mut at_level: impl FnMut(usize, *mut Link),
) -> (*mut Node, Ordering) {
    let p = prefix(target);
    let mut links = head;
    let mut level = height;
    let mut next = NULL_LINK;
    // The last node found not to sort before the target and how it compared: met again one level down, it needs
    // no second compare.
    let mut after = ptr::null_mut();
    let mut after_ord = Ordering::Greater;
    while level > 0 {
        level -= 1;
        // SAFETY: `links` is a live tower with more than `level` links (head: `height`; a node reached at a level
        // has a tower above it), and every link is null or a live node with its prefix.
        unsafe {
            next = *links.add(level);
            while !next.next.is_null() && next.next != after {
                let ord = compare(next, p, target);
                if ord == Ordering::Greater || (ord == Ordering::Equal && !or_equal) {
                    after_ord = ord;
                    break;
                }
                links = tower(next.next);
                next = *links.add(level);
            }
        }
        after = next.next;
        at_level(level, links);
    }
    (next.next, after_ord)
}

#[inline(always)]
const fn align_up(n: usize) -> usize {
    (n + ALIGN - 1) & !(ALIGN - 1)
}

/// A per-core ordered map from keys to values or tombstones (module docs).
pub struct Memtable<S: ChunkSource> {
    /// The head's tower: level `l` links to the first node of height above `l`.
    head: [Link; MAX_HEIGHT],
    /// Levels in use (the tallest tower).
    height: usize,
    len: usize,
    rng: u64,
    /// The current chunk's next free byte, and the bytes left after it.
    bump: *mut u8,
    left: usize,
    /// The newest chunk and large block (each links to the previous one); null when none.
    chunks: *mut u8,
    larges: *mut u8,
    used: usize,
    garbage: usize,
    chunk: Layout,
    /// Parts larger than this get a large block.
    large_min: usize,
    cap: usize,
    source: S,
}

// SAFETY: the memtable owns every node and block it points to (nothing else holds them), so moving it to another
// thread moves them too; the source moves with it.
unsafe impl<S: ChunkSource + Send> Send for Memtable<S> {}
// SAFETY: `&self` methods only read (no interior mutability), and `&mut self` excludes them.
unsafe impl<S: ChunkSource + Sync> Sync for Memtable<S> {}

impl<S: ChunkSource> Memtable<S> {
    /// An empty memtable. Takes no memory yet.
    pub fn new(config: Config, source: S) -> Result<Memtable<S>, ConfigError> {
        if config.chunk_size < MIN_CHUNK || !config.chunk_size.is_multiple_of(ALIGN) {
            return Err(ConfigError::ChunkSize);
        }
        let chunk = Layout::from_size_align(config.chunk_size, CHUNK_ALIGN).map_err(|_| ConfigError::ChunkSize)?;
        Ok(Memtable {
            head: [NULL_LINK; MAX_HEIGHT],
            height: 1,
            len: 0,
            // xorshift needs a nonzero state.
            rng: config.seed | 1,
            bump: ptr::null_mut(),
            left: 0,
            chunks: ptr::null_mut(),
            larges: ptr::null_mut(),
            used: 0,
            garbage: 0,
            chunk,
            large_min: config.chunk_size / 4 + 1,
            cap: config.cap,
            source,
        })
    }

    /// Entries, tombstones included.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes taken from the source (chunks and large blocks, by [`ChunkSource::footprint`]).
    pub fn bytes_used(&self) -> usize {
        self.used
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Bytes of value slots that hold no live value: overwritten or deleted values, and the unused tail of a slot
    /// that took a shorter value in place.
    pub fn garbage(&self) -> usize {
        self.garbage
    }

    /// Sets `key` to `value`, written by LSN `seq`.
    pub fn insert(&mut self, key: &[u8], value: &[u8], seq: u64) -> Result<(), Error> {
        self.put(key, Some(value), seq)
    }

    /// Deletes `key` (a tombstone, also when the key is absent here: it shadows older tables), by LSN `seq`.
    pub fn delete(&mut self, key: &[u8], seq: u64) -> Result<(), Error> {
        self.put(key, None, seq)
    }

    /// What `key` maps to, or `None` when this memtable has no entry for it.
    pub fn get(&self, key: &[u8]) -> Option<Lookup<'_>> {
        let head = self.head.as_ptr().cast_mut();
        // SAFETY: nodes live until the memtable drops and change only under `&mut self`, which the borrow excludes;
        // `descend` only reads through `head`.
        unsafe {
            let (n, ord) = descend(head, self.height, key, false, |_, _| {});
            (!n.is_null() && ord == Ordering::Equal).then(|| lookup(n))
        }
    }

    /// Every entry in key order.
    pub fn iter(&self) -> Iter<'_> {
        Iter { node: self.head[0].next, end: Bound::Unbounded, _borrow: PhantomData }
    }

    /// The entries from the first key at or after `key`, in order.
    pub fn seek(&self, key: &[u8]) -> Iter<'_> {
        Iter { node: self.seek_node(Bound::Included(key)), end: Bound::Unbounded, _borrow: PhantomData }
    }

    /// The entries whose keys are in `range`, in order.
    pub fn range<'a, R: RangeBounds<&'a [u8]>>(&'a self, range: R) -> Iter<'a> {
        let node = self.seek_node(range.start_bound().cloned());
        Iter { node, end: range.end_bound().cloned(), _borrow: PhantomData }
    }

    /// Read-only from now on (for the flush).
    pub fn freeze(self) -> Frozen<S> {
        Frozen(self)
    }

    /// The first node inside `start`, or null.
    fn seek_node(&self, start: Bound<&[u8]>) -> *mut Node {
        // `descend` only reads through `head`.
        let head = self.head.as_ptr().cast_mut();
        // SAFETY: every reachable node is live (they are freed only on drop).
        unsafe {
            match start {
                Bound::Unbounded => self.head[0].next,
                Bound::Included(k) => descend(head, self.height, k, false, |_, _| {}).0,
                Bound::Excluded(k) => descend(head, self.height, k, true, |_, _| {}).0,
            }
        }
    }

    fn put(&mut self, key: &[u8], value: Option<&[u8]>, seq: u64) -> Result<(), Error> {
        let key_len = u32::try_from(key.len()).map_err(|_| Error::TooLarge)?;
        let vlen = value.map_or(0, <[u8]>::len);
        let vlen32 = u32::try_from(vlen).map_err(|_| Error::TooLarge)?;
        let head = self.head.as_mut_ptr();
        // Per level, the tower to link the new node after; null for the head (re-derived after `reserve`, whose
        // `&mut self` invalidates pointers into `self.head` taken before it).
        let mut preds = [ptr::null_mut(); MAX_HEIGHT];
        // SAFETY: every reachable node is live; `head` is this memtable's tower of `height` links.
        let (found, ord) = unsafe {
            descend(head, self.height, key, false, |l, links| {
                preds[l] = if links == head { ptr::null_mut() } else { links }
            })
        };
        if !found.is_null() && ord == Ordering::Equal {
            return self.overwrite(found, value, vlen32, seq);
        }

        // The height is drawn now but kept only if the write succeeds: a refused write leaves the RNG as it was.
        let (height, rng) = self.random_height();
        let node_size = NODE_HDR + height * LINK + key.len();
        let node_large = node_size >= self.large_min;
        let value_large = vlen >= self.large_min;
        // The node and its value in one bump when they are small together; else each part by its own size.
        let (bump, large, value_at) = if node_size.checked_add(vlen).ok_or(Error::TooLarge)? < self.large_min {
            (align_up(node_size + vlen), [0, 0], Part::AfterKey)
        } else {
            let bump = if node_large { 0 } else { align_up(node_size) } + if value_large { 0 } else { align_up(vlen) };
            let value_at = match (vlen, value_large, node_large) {
                (0, _, _) => Part::None,
                (_, true, true) => Part::Large(1),
                (_, true, false) => Part::Large(0),
                (_, false, true) => Part::Bump(0),
                (_, false, false) => Part::Bump(align_up(node_size)),
            };
            let large = match (node_large, value_large && vlen > 0) {
                (true, true) => [node_size, vlen],
                (true, false) => [node_size, 0],
                (false, true) => [vlen, 0],
                (false, false) => [0, 0],
            };
            (bump, large, value_at)
        };
        let (bumped, blocks) = self.reserve(bump, large)?;
        self.rng = rng;
        let n: *mut Node = if node_large { blocks[0] } else { bumped }.cast();
        let value_ptr = match value_at {
            Part::None => NonNull::dangling().as_ptr(),
            // SAFETY (both): inside the bump `reserve` returned, which holds the node then the value.
            Part::AfterKey => unsafe { bumped.add(node_size) },
            Part::Bump(off) => unsafe { bumped.add(off) },
            Part::Large(i) => blocks[i],
        };
        let head = self.head.as_mut_ptr();
        // SAFETY: `n` is a fresh, aligned block of `node_size` bytes and `value_ptr` one of `vlen` bytes (or dangling
        // with `vlen == 0`), neither reachable yet; `key` and `value` are caller memory, not ours (`&mut self` rules
        // out a borrow of this memtable). Each non-null `preds[l]` is a live tower taller than `l`; the rest is the
        // head (also for the levels this node adds).
        unsafe {
            n.write(Node {
                seq,
                value: value_ptr,
                value_len: vlen32,
                value_cap: vlen32,
                key_len,
                height: height as u8,
                deleted: value.is_none(),
            });
            if let Some(v) = value {
                ptr::copy_nonoverlapping(v.as_ptr(), value_ptr, vlen);
            }
            ptr::copy_nonoverlapping(key.as_ptr(), n.cast::<u8>().add(NODE_HDR + height * LINK), key.len());
            let links = tower(n);
            let to_n = Link { next: n, prefix: prefix(key) };
            for (l, &pred) in preds.iter().enumerate().take(height) {
                let pred = if pred.is_null() { head } else { pred };
                *links.add(l) = *pred.add(l);
                *pred.add(l) = to_n;
            }
        }
        self.height = self.height.max(height);
        self.len += 1;
        Ok(())
    }

    /// Writes a new value (or a tombstone) over the live node `n`.
    fn overwrite(&mut self, n: *mut Node, value: Option<&[u8]>, vlen: u32, seq: u64) -> Result<(), Error> {
        // SAFETY: `n` is live and `&mut self` means nothing borrows it.
        let (old_len, cap) = unsafe {
            // A caller bug (writes come in LSN order); checked in debug builds only, release keeps the given `seq`.
            debug_assert!(seq >= (*n).seq, "memtable: LSN {seq} written after {}", (*n).seq);
            ((*n).value_len as usize, (*n).value_cap)
        };
        let len = vlen as usize;
        if vlen > cap {
            let (bumped, blocks) = match len >= self.large_min {
                true => self.reserve(0, [len, 0])?,
                false => self.reserve(align_up(len), [0, 0])?,
            };
            let slot = if len >= self.large_min { blocks[0] } else { bumped };
            // The old slot is all garbage now (its unused tail already counted).
            self.garbage += old_len;
            // SAFETY: as above; the new slot has `len` bytes.
            unsafe {
                (*n).value = slot;
                (*n).value_cap = vlen;
            }
        } else {
            self.garbage = self.garbage + old_len - len;
        }
        // SAFETY: `n.value` has room for `len` bytes; `value` is caller memory (not ours, `&mut self`).
        unsafe {
            if let Some(v) = value {
                ptr::copy_nonoverlapping(v.as_ptr(), (*n).value, len);
            }
            (*n).value_len = vlen;
            (*n).deleted = value.is_none();
            (*n).seq = seq;
        }
        Ok(())
    }

    /// 1 + the trailing zero bits of a xorshift64 output (per `LEVEL_BITS`): height `h` with probability `(1/2)^h`.
    /// Returns the height and the RNG's next state (stored by the caller).
    fn random_height(&self) -> (usize, u64) {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (1 + ((x.trailing_zeros() / LEVEL_BITS) as usize).min(MAX_HEIGHT - 1), x)
    }

    /// Memory for one write: `bump` bytes from the arena (a multiple of 8, 0 for none) and a large block for each
    /// nonzero size in `large`. `bump` is at most two parts below `large_min`, each rounded up to 8: `<= chunk/2 + 14
    /// <= chunk - CHUNK_HDR` for any chunk of at least `MIN_CHUNK`, so a fresh chunk holds it. Checks the cap for all
    /// of it, then allocates; on an error nothing changed.
    fn reserve(&mut self, bump: usize, large: [usize; 2]) -> Result<(*mut u8, [*mut u8; 2]), Error> {
        let mut layouts = [None; 2];
        let mut cost = 0usize;
        for (layout, &size) in layouts.iter_mut().zip(&large) {
            if size > 0 {
                let l = size
                    .checked_add(LARGE_HDR)
                    .and_then(|s| Layout::from_size_align(s, ALIGN).ok())
                    .ok_or(Error::TooLarge)?;
                cost = cost.checked_add(self.source.footprint(l)).ok_or(Error::NeverFits)?;
                *layout = Some(l);
            }
        }
        // What the write takes in an empty memtable (which has no chunk to bump from yet).
        let alone = match bump {
            0 => Some(cost),
            _ => cost.checked_add(self.source.footprint(self.chunk)),
        };
        if alone.is_none_or(|a| a > self.cap) {
            return Err(Error::NeverFits);
        }
        let new_chunk = bump > self.left;
        if new_chunk {
            cost += self.source.footprint(self.chunk);
        }
        if self.used.checked_add(cost).is_none_or(|u| u > self.cap) {
            return Err(Error::Full);
        }

        let mut blocks = [ptr::null_mut::<u8>(); 2];
        for i in 0..2 {
            let Some(l) = layouts[i] else { continue };
            match self.source.alloc(l) {
                Some(p) => blocks[i] = p.as_ptr(),
                None => {
                    self.free_blocks(&blocks, &layouts);
                    return Err(Error::OutOfMemory);
                }
            }
        }
        if new_chunk {
            let Some(c) = self.source.alloc(self.chunk) else {
                self.free_blocks(&blocks, &layouts);
                return Err(Error::OutOfMemory);
            };
            let c = c.as_ptr();
            // SAFETY: a fresh chunk of `chunk.size() >= MIN_CHUNK` bytes, aligned for a pointer; the header is its
            // first word, and `bump <= size - CHUNK_HDR` (see above).
            unsafe {
                c.cast::<*mut u8>().write(self.chunks);
                self.bump = c.add(CHUNK_HDR);
            }
            self.chunks = c;
            self.left = self.chunk.size() - CHUNK_HDR;
        }
        let bumped = self.bump;
        // SAFETY: `bump <= left`: the result stays inside the current chunk (or one past its end).
        self.bump = unsafe { self.bump.add(bump) };
        self.left -= bump;
        for i in 0..2 {
            let Some(l) = layouts[i] else { continue };
            // SAFETY: a fresh block of `l.size() >= LARGE_HDR` bytes, aligned to 8: the header's two words, then
            // the part.
            unsafe {
                blocks[i].cast::<*mut u8>().write(self.larges);
                blocks[i].cast::<usize>().add(1).write(l.size());
                self.larges = blocks[i];
                blocks[i] = blocks[i].add(LARGE_HDR);
            }
        }
        self.used += cost;
        Ok((bumped, blocks))
    }

    /// Frees the blocks allocated so far by a failed `reserve`.
    fn free_blocks(&mut self, blocks: &[*mut u8; 2], layouts: &[Option<Layout>; 2]) {
        for (&b, l) in blocks.iter().zip(layouts) {
            if let (Some(b), Some(l)) = (NonNull::new(b), l) {
                // SAFETY: `b` came from `alloc` with `l` just now and is not linked anywhere.
                unsafe { self.source.free(b, *l) }
            }
        }
    }
}

/// Where a new node's value goes.
#[derive(Clone, Copy)]
enum Part {
    /// No bytes.
    None,
    /// Right after the key, in the node's bump.
    AfterKey,
    /// At this offset in the bump (separate from the node: the node is large, or the two are bumped side by side).
    Bump(usize),
    /// In the large block with this index.
    Large(usize),
}

impl<S: ChunkSource> Drop for Memtable<S> {
    fn drop(&mut self) {
        let mut c = self.chunks;
        while let Some(p) = NonNull::new(c) {
            // SAFETY: every chunk starts with the link to the previous one and came from `alloc` with `self.chunk`;
            // nothing reaches it after the drop.
            unsafe {
                c = c.cast::<*mut u8>().read();
                self.source.free(p, self.chunk);
            }
        }
        let mut b = self.larges;
        while let Some(p) = NonNull::new(b) {
            // SAFETY: every large block starts with the link to the previous one and its layout's size (align 8,
            // as allocated in `reserve`).
            unsafe {
                b = b.cast::<*mut u8>().read();
                let size = large_size(p);
                self.source.free(p, Layout::from_size_align_unchecked(size, ALIGN));
            }
        }
    }
}

/// A large block's layout size (its second header word).
///
/// # Safety
///
/// `p` is a live large block.
unsafe fn large_size(p: NonNull<u8>) -> usize {
    // SAFETY: the header's second word, written by `reserve`.
    unsafe { p.as_ptr().cast::<usize>().add(1).read() }
}

/// A memtable that takes no more writes (for the flush).
pub struct Frozen<S: ChunkSource>(Memtable<S>);

impl<S: ChunkSource> Frozen<S> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn bytes_used(&self) -> usize {
        self.0.bytes_used()
    }

    pub fn cap(&self) -> usize {
        self.0.cap()
    }

    pub fn garbage(&self) -> usize {
        self.0.garbage()
    }

    pub fn get(&self, key: &[u8]) -> Option<Lookup<'_>> {
        self.0.get(key)
    }

    pub fn iter(&self) -> Iter<'_> {
        self.0.iter()
    }

    pub fn seek(&self, key: &[u8]) -> Iter<'_> {
        self.0.seek(key)
    }

    pub fn range<'a, R: RangeBounds<&'a [u8]>>(&'a self, range: R) -> Iter<'a> {
        self.0.range(range)
    }
}

/// Entries in key order: `(key, entry)`.
pub struct Iter<'a> {
    /// The next node, or null.
    node: *mut Node,
    end: Bound<&'a [u8]>,
    _borrow: PhantomData<&'a Node>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a [u8], Lookup<'a>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let n = self.node;
        if n.is_null() {
            return None;
        }
        // SAFETY: the iterator borrows the memtable for `'a`: its nodes are live and unchanged for that long.
        unsafe {
            let k = key(n);
            let inside = match self.end {
                Bound::Unbounded => true,
                Bound::Included(e) => k <= e,
                Bound::Excluded(e) => k < e,
            };
            if !inside {
                self.node = ptr::null_mut();
                return None;
            }
            self.node = (*tower(n)).next;
            Some((k, lookup(n)))
        }
    }
}

impl FusedIterator for Iter<'_> {}
