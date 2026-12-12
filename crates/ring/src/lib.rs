//! Bounded lock-free single-producer single-consumer (SPSC) ring for SifrDB's cross-core messages (roadmap 2.1,
//! ADR 0005: one ring for every ordered pair of cores).
//!
//! [`Ring<T, N>`] stores `N` slots inline (`N` a power of two, checked at compile time, so the index mask is a
//! constant), never allocates and never locks. [`Ring::split`] hands out the only [`Producer`] and the only
//! [`Consumer`]; both are `Send` (move each to its core) but neither is `Clone` or `Sync`, so the types enforce one
//! producer and one consumer. A ring can live in a `static` ([`Ring::new`] is `const`) or be built in place in a heap
//! allocation ([`Ring::init_in_place`], no stack copy of the slots).
//!
//! ```
//! let ring: spsc_ring::Ring<u64, 8> = spsc_ring::Ring::new();
//! let (mut tx, mut rx) = ring.split().expect("first split");
//! assert_eq!(tx.push_slice(&[1, 2, 3]), 3);
//! assert_eq!(rx.try_pop(), Some(1));
//! let mut rest = [0; 4];
//! assert_eq!(rx.pop_slice(&mut rest), 2);
//! assert_eq!(rest[..2], [2, 3]);
//! ```
//!
//! # Layout
//!
//! `tail` (written only by the producer) and `head` (written only by the consumer) are free-running `usize` counters
//! (they wrap at `usize::MAX`; `tail - head`, computed wrapping, is the number of items, in `0..=N`, so all `N` slots
//! are usable). Each sits alone on a 128-byte-aligned block: x86's L2 spatial prefetcher fetches cache lines in
//! 128-byte-aligned pairs (Intel optimization manual, "spatial prefetcher"), so 64-byte padding would still let a write
//! to one index pull the other core's line along. The slots follow the two blocks.
//!
//! Each handle keeps its own index and a **cached copy of the other side's index** (as in Rigtorp's SPSC queue), in the
//! handle itself, so in memory owned by the core that uses it. The producer reads the shared `head` only when its
//! cached copy cannot cover the request (for a single push: says the ring is full; the consumer, symmetrically, reads
//! `tail` when its copy cannot cover the request); while the cache covers it, a push touches the slot and the
//! producer's own `tail` line and nothing else. A batch of `k` items reloads the other index only if the cache shows
//! fewer than `min(k, N)` (so asking for more than `N`, e.g. `consume(usize::MAX, ..)`, does not force a reload when the
//! cache already shows a full or empty ring); it reloads at most once and publishes its own index **once**.
//!
//! # Memory ordering
//!
//! - **Producer → consumer (the item).** The producer writes the slot, then stores `tail` with `Release`. The
//!   consumer loads `tail` with `Acquire`; seeing a value `t` makes every slot write before that store (all slots
//!   `< t`) visible, so the reads of those slots see the items.
//! - **Consumer → producer (the free slot).** The consumer reads (moves out) the slot, then stores `head` with
//!   `Release`. The producer loads `head` with `Acquire` before reusing slots `< head + N`, so the consumer's read of a
//!   slot happens before the producer's next write to it (no write-after-read race).
//! - **Cached indices.** The cached copy of the other side's index is a value that side once published; indices only
//!   grow, so a stale copy is an *underestimate*: the producer may think the ring fuller than it is, the consumer may
//!   think it emptier. Both errors are conservative (a spurious "full" or "empty", resolved by reloading), never an
//!   access to a slot the other side still owns. The happens-before edge for a slot was made by the `Acquire` load
//!   that produced the cached value, and it still covers every slot that value allows.
//! - **Own index.** Each side is the only writer of its index, so it keeps the current value in its handle and never
//!   reads its own atomic back.
//! - **`len` and friends** are snapshots: they load the other side's index (and, on [`Ring`], both) once, and the
//!   answer may be stale by the time it is used. [`Ring::len`] loads `head` with `Acquire` first, so the `tail` it
//!   loads next is at least that `head` (the consumer saw that `tail` before publishing the `head`).
//!
//! On x86 (TSO) `Acquire` loads and `Release` stores compile to plain `mov`s; the orderings matter for the compiler
//! and for the loom model (`tests/loom.rs`).
//!
//! # Panics in callbacks
//!
//! [`Consumer::consume`] publishes the items its callback already took even if the callback panics (no double drop).
//! If the iterator given to [`Producer::push_iter`] panics, the items it already yielded are published too.

#![cfg_attr(not(any(test, loom)), no_std)]

mod sync;

use core::{cell::Cell, fmt, marker::PhantomData, mem::MaybeUninit};

use sync::{AtomicBool, AtomicUsize, Ordering, UnsafeCell};

/// Alignment of each shared index: a pair of 64-byte cache lines, the unit of x86's adjacent-line prefetcher.
pub const INDEX_ALIGN: usize = 128;

/// One shared index alone on an [`INDEX_ALIGN`]-byte block.
#[repr(C, align(128))]
struct Padded<T>(T);

/// The producer's block: its index and the split flag. The flag is touched only by [`Ring::split`], so it costs
/// nothing here, and keeping it out of the slot area lets the slots start on an [`INDEX_ALIGN`] boundary.
#[repr(C)]
struct TailBlock {
    /// Next slot to write; written only by the producer.
    index: AtomicUsize,
    /// Set by the first [`Ring::split`].
    split: AtomicBool,
}

const _: () = assert!(align_of::<Padded<u8>>() == INDEX_ALIGN && size_of::<Padded<usize>>() == INDEX_ALIGN);
const _: () = assert!(size_of::<Padded<TailBlock>>() == INDEX_ALIGN);

type Slot<T> = UnsafeCell<MaybeUninit<T>>;

/// A bounded SPSC ring of `N` items of type `T`. `N` must be a power of two (a compile-time error otherwise).
///
/// Dropping the ring drops the items still in it.
///
/// ```compile_fail,E0080
/// let ring: spsc_ring::Ring<u8, 3> = spsc_ring::Ring::new(); // 3 is not a power of two
/// ```
///
/// ```compile_fail,E0080
/// let ring: spsc_ring::Ring<u8, 0> = spsc_ring::Ring::new();
/// ```
///
/// A handle borrows the ring, so the ring cannot be dropped or moved while one is alive:
///
/// ```compile_fail,E0505
/// let ring: spsc_ring::Ring<u8, 2> = spsc_ring::Ring::new();
/// let (mut tx, _rx) = ring.split().unwrap();
/// drop(ring);
/// tx.try_push(1).unwrap();
/// ```
#[repr(C)]
pub struct Ring<T, const N: usize> {
    /// The producer's index (and the split flag), at offset 0.
    tail: Padded<TailBlock>,
    /// Next slot to read; written only by the consumer. At offset [`INDEX_ALIGN`].
    head: Padded<AtomicUsize>,
    /// Slot `i & MASK` holds item `i`; items `head..tail` are initialized. Starts at offset `2 * INDEX_ALIGN`, so a
    /// slot of a cache-line-sized `T` occupies exactly one line.
    slots: [Slot<T>; N],
}

// SAFETY: the ring hands each item from exactly one thread (the producer's) to exactly one other (the consumer's), so
// sharing `&Ring` between threads needs `T: Send` and nothing more; the slots are only accessed through the unique
// `Producer`/`Consumer` handles under the index protocol described in the crate docs.
unsafe impl<T: Send, const N: usize> Sync for Ring<T, N> {}

impl<T, const N: usize> Ring<T, N> {
    /// `N - 1`. Evaluating it rejects an `N` that is not a power of two (including 0) at compile time.
    const MASK: usize = {
        assert!(N.is_power_of_two(), "ring capacity N must be a power of two");
        N - 1
    };

    /// An empty ring.
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        Self::starting_at(0)
    }

    /// An empty ring (loom's atomics are not `const`).
    #[cfg(loom)]
    pub fn new() -> Self {
        Self::starting_at(0)
    }

    /// An empty ring whose indices start at `index` (tests start near `usize::MAX` to cross the wrap).
    #[cfg(not(loom))]
    const fn starting_at(index: usize) -> Self {
        let _: usize = Self::MASK;
        Self {
            tail: Padded(TailBlock { index: AtomicUsize::new(index), split: AtomicBool::new(false) }),
            head: Padded(AtomicUsize::new(index)),
            slots: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N],
        }
    }

    #[cfg(loom)]
    fn starting_at(index: usize) -> Self {
        let _: usize = Self::MASK;
        Self {
            tail: Padded(TailBlock { index: AtomicUsize::new(index), split: AtomicBool::new(false) }),
            head: Padded(AtomicUsize::new(index)),
            slots: core::array::from_fn(|_| UnsafeCell::new(MaybeUninit::uninit())),
        }
    }

    /// Initializes an empty ring in `place` (e.g. a fresh heap allocation) and returns it. Only the indices and the
    /// split flag are written; the slots stay uninitialized, so this costs the same for any `N` and never puts the
    /// slots on the stack.
    ///
    /// For a `Box`: `let mut b = Box::new_uninit(); Ring::init_in_place(&mut b);` then `unsafe { b.assume_init() }`.
    #[cfg(not(loom))]
    pub fn init_in_place(place: &mut MaybeUninit<Self>) -> &mut Self {
        let _: usize = Self::MASK;
        let ring = place.as_mut_ptr();
        // SAFETY: `ring` points to writable, aligned memory for a `Self` (it comes from `place`). The two writes
        // initialize every field except `slots`, whose type (`UnsafeCell<MaybeUninit<T>>` items) is valid
        // uninitialized; padding needs no value. So `place` then holds a valid `Self`.
        unsafe {
            (&raw mut (*ring).tail)
                .write(Padded(TailBlock { index: AtomicUsize::new(0), split: AtomicBool::new(false) }));
            (&raw mut (*ring).head).write(Padded(AtomicUsize::new(0)));
            place.assume_init_mut()
        }
    }

    /// Returns the ring's only producer and consumer, or `None` if the ring was already split.
    pub fn split(&self) -> Option<(Producer<'_, T, N>, Consumer<'_, T, N>)> {
        // The swap only has to pick one winner; the indices it reads next were set by the ring's construction, which
        // happens-before any `&self`.
        if self.tail.0.split.swap(true, Ordering::Relaxed) {
            return None;
        }
        let tail = self.tail.0.index.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Relaxed);
        Some((
            Producer {
                ring: self,
                tail,
                head_cache: head,
                #[cfg(test)]
                refreshes: 0,
                _not_sync: PhantomData,
            },
            Consumer {
                ring: self,
                head,
                tail_cache: tail,
                #[cfg(test)]
                refreshes: 0,
                _not_sync: PhantomData,
            },
        ))
    }

    /// The number of slots, `N`.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// A snapshot of the number of items (in `0..=N`), from any thread.
    pub fn len(&self) -> usize {
        // `head` first, with `Acquire`: the `tail` loaded after it is at least `head` (see the crate docs). It may be
        // more than `N` ahead of the `head` we saw if both moved in between, hence the `min`.
        let head = self.head.0.load(Ordering::Acquire);
        let tail = self.tail.0.index.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(N)
    }

    /// A snapshot: whether the ring holds no items.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A snapshot: whether every slot holds an item.
    pub fn is_full(&self) -> bool {
        self.len() == N
    }
}

impl<T, const N: usize> Default for Ring<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Drop for Ring<T, N> {
    fn drop(&mut self) {
        if !core::mem::needs_drop::<T>() {
            return;
        }
        // `&mut self`: no handle is alive and every index store happens-before this, so `Relaxed` reads suffice.
        let tail = self.tail.0.index.load(Ordering::Relaxed);
        let mut index = self.head.0.load(Ordering::Relaxed);
        while index != tail {
            // SAFETY: items `head..tail` are initialized (pushed, not popped) and owned by the ring; each is dropped
            // once, and nothing else can access the slots during `drop`.
            self.slots[index & Self::MASK].with_mut(|slot| unsafe { (*slot).assume_init_drop() });
            index = index.wrapping_add(1);
        }
    }
}

impl<T, const N: usize> fmt::Debug for Ring<T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ring").field("capacity", &N).field("len", &self.len()).finish_non_exhaustive()
    }
}

/// The writing end of a [`Ring`]. `Send` if `T` is; not `Clone`, not `Sync`.
///
/// ```compile_fail,E0277
/// // `Rc` is not `Send`, so neither is a handle carrying it.
/// let ring: spsc_ring::Ring<std::rc::Rc<u8>, 2> = spsc_ring::Ring::new();
/// let (tx, _rx) = ring.split().unwrap();
/// std::thread::scope(|s| {
///     s.spawn(move || drop(tx));
/// });
/// ```
///
/// ```compile_fail,E0599
/// let ring: spsc_ring::Ring<u8, 2> = spsc_ring::Ring::new();
/// let (tx, _rx) = ring.split().unwrap();
/// let second = tx.clone(); // only one producer
/// ```
///
/// ```compile_fail,E0277
/// fn shared<S: Sync>(_: &S) {}
/// let ring: spsc_ring::Ring<u8, 2> = spsc_ring::Ring::new();
/// let (tx, _rx) = ring.split().unwrap();
/// shared(&tx); // a handle cannot be used from two threads at once
/// ```
pub struct Producer<'a, T, const N: usize> {
    ring: &'a Ring<T, N>,
    /// Our copy of `ring.tail` (we are its only writer).
    tail: usize,
    /// The last `ring.head` we loaded; at most the real one.
    head_cache: usize,
    /// Test hook: how many times `head` was loaded.
    #[cfg(test)]
    refreshes: usize,
    /// `Cell` is `Send` but not `Sync`: a handle may move to another thread but not be shared.
    _not_sync: PhantomData<Cell<()>>,
}

impl<'a, T, const N: usize> Producer<'a, T, N> {
    /// Free slots according to the cached `head` (at most the real number).
    #[inline(always)]
    fn free_cached(&self) -> usize {
        N - self.tail.wrapping_sub(self.head_cache)
    }

    /// Reloads `head` and returns the free slots.
    #[inline]
    fn refresh(&mut self) -> usize {
        #[cfg(test)]
        {
            self.refreshes += 1;
        }
        // Pairs with the consumer's `Release` store of `head`: its reads of slots `< head` happen-before our writes.
        self.head_cache = self.ring.head.0.load(Ordering::Acquire);
        self.free_cached()
    }

    /// Free slots for a write of `wanted` items: the cached count, refreshed only if it cannot cover `min(wanted, N)`
    /// (no more could ever be free, so a request above `N` does not force a load of `head`). At most `N`.
    #[inline(always)]
    fn free_for(&mut self, wanted: usize) -> usize {
        let free = self.free_cached();
        // The `min(N)` is a no-op (indices never drift more than `N` apart) that tells LLVM the batch fits the array,
        // so the slot-range bounds checks fold away.
        if free < wanted.min(N) { self.refresh().min(N) } else { free.min(N) }
    }

    /// Publishes `count` items written after `tail`.
    #[inline(always)]
    fn publish(&mut self, count: usize) {
        self.tail = self.tail.wrapping_add(count);
        // Pairs with the consumer's `Acquire` load of `tail`: our slot writes happen-before its reads.
        self.ring.tail.0.index.store(self.tail, Ordering::Release);
    }

    /// Writes `item` into the slot `offset` places after `tail`.
    ///
    /// # Safety
    /// That slot must be free (`offset < free`, checked against a loaded `head`).
    #[inline(always)]
    unsafe fn write(&self, offset: usize, item: T) {
        let slot = &self.ring.slots[self.tail.wrapping_add(offset) & Ring::<T, N>::MASK];
        // SAFETY: the caller guarantees the slot is free: the consumer has finished with it (the `Acquire` load of
        // `head` ordered its read before this write) and will not read it until we publish a `tail` past it.
        slot.with_mut(|slot| unsafe { slot.write(MaybeUninit::new(item)) });
    }

    /// Free slots, for a caller about to write up to `wanted` items: at least `min(wanted, free now)` (exact when it is
    /// below that) and at most `N`. Loads the consumer's index only if the cached count is below `min(wanted, N)`,
    /// like the push operations.
    #[inline]
    pub fn free(&mut self, wanted: usize) -> usize {
        self.free_for(wanted)
    }

    /// Pushes `item`, or gives it back if the ring is full.
    #[inline]
    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        if self.free_for(1) == 0 {
            return Err(item);
        }
        // SAFETY: there is at least one free slot.
        unsafe { self.write(0, item) };
        self.publish(1);
        Ok(())
    }

    /// Pushes as many items from the front of `items` as fit and returns how many; publishes them at once.
    #[inline]
    #[must_use = "items past the returned count were not pushed"]
    pub fn push_slice(&mut self, items: &[T]) -> usize
    where
        T: Copy,
    {
        let count = self.free_for(items.len()).min(items.len());
        if count == 0 {
            return 0;
        }
        let start = self.tail & Ring::<T, N>::MASK;
        let first = count.min(N - start);
        // SAFETY: the `count` slots from `tail` are free (`count <= free`); `first` of them run to the end of the
        // array and the rest wrap to its start.
        unsafe {
            write_run(&self.ring.slots[start..start + first], &items[..first]);
            write_run(&self.ring.slots[..count - first], &items[first..count]);
        }
        self.publish(count);
        count
    }

    /// Pushes items from `items` while there is room and returns how many; publishes them at once. Takes an item from
    /// the iterator only when it has a slot for it, so nothing is lost: the rest stay in the iterator.
    #[inline]
    pub fn push_iter<I: IntoIterator<Item = T>>(&mut self, items: I) -> usize {
        let mut items = items.into_iter();
        let mut free = self.free_cached();
        let mut refreshed = false;
        // Publishes what was written even if `next` panics.
        let mut batch = PushBatch { producer: self, written: 0 };
        loop {
            if batch.written == free {
                if refreshed {
                    break;
                }
                refreshed = true;
                free = batch.producer.refresh();
                if batch.written == free {
                    break;
                }
            }
            let Some(item) = items.next() else { break };
            // SAFETY: `written < free`, so the slot is free.
            unsafe { batch.producer.write(batch.written, item) };
            batch.written += 1;
        }
        batch.written
    }

    /// The number of slots, `N`.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// A snapshot of the number of items in the ring (exact for our side; the consumer may have taken more since).
    pub fn len(&self) -> usize {
        self.tail.wrapping_sub(self.ring.head.0.load(Ordering::Acquire))
    }

    /// A snapshot: whether the ring is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A snapshot: whether a push would fail now.
    pub fn is_full(&self) -> bool {
        self.len() == N
    }
}

impl<T, const N: usize> fmt::Debug for Producer<'_, T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer").field("capacity", &N).field("tail", &self.tail).finish_non_exhaustive()
    }
}

/// Publishes the items of a [`Producer::push_iter`] batch when dropped, also on unwind.
struct PushBatch<'p, 'a, T, const N: usize> {
    producer: &'p mut Producer<'a, T, N>,
    written: usize,
}

impl<T, const N: usize> Drop for PushBatch<'_, '_, T, N> {
    #[inline]
    fn drop(&mut self) {
        if self.written != 0 {
            self.producer.publish(self.written);
        }
    }
}

/// The reading end of a [`Ring`]. `Send` if `T` is; not `Clone`, not `Sync`.
///
/// ```compile_fail,E0599
/// let ring: spsc_ring::Ring<u8, 2> = spsc_ring::Ring::new();
/// let (_tx, rx) = ring.split().unwrap();
/// let second = rx.clone(); // only one consumer
/// ```
///
/// ```compile_fail,E0277
/// fn shared<S: Sync>(_: &S) {}
/// let ring: spsc_ring::Ring<u8, 2> = spsc_ring::Ring::new();
/// let (_tx, rx) = ring.split().unwrap();
/// shared(&rx);
/// ```
pub struct Consumer<'a, T, const N: usize> {
    ring: &'a Ring<T, N>,
    /// Our copy of `ring.head` (we are its only writer).
    head: usize,
    /// The last `ring.tail` we loaded; at most the real one.
    tail_cache: usize,
    /// Test hook: how many times `tail` was loaded.
    #[cfg(test)]
    refreshes: usize,
    _not_sync: PhantomData<Cell<()>>,
}

impl<'a, T, const N: usize> Consumer<'a, T, N> {
    /// Items available according to the cached `tail` (at most the real number).
    #[inline(always)]
    fn available_cached(&self) -> usize {
        self.tail_cache.wrapping_sub(self.head)
    }

    /// Items available for a read of `wanted`: the cached count, refreshed (one `Acquire` load) only if it cannot cover
    /// `min(wanted, N)` (no more could ever be available). At most `N`.
    #[inline(always)]
    fn available_for(&mut self, wanted: usize) -> usize {
        let available = self.available_cached();
        if available < wanted.min(N) {
            #[cfg(test)]
            {
                self.refreshes += 1;
            }
            // Pairs with the producer's `Release` store of `tail`: its writes of slots `< tail` happen-before our reads.
            self.tail_cache = self.ring.tail.0.index.load(Ordering::Acquire);
            // `min(N)`: see `Producer::free_for`.
            self.available_cached().min(N)
        } else {
            available.min(N)
        }
    }

    /// Releases `count` slots read after `head` back to the producer.
    #[inline(always)]
    fn publish(&mut self, count: usize) {
        self.head = self.head.wrapping_add(count);
        // Pairs with the producer's `Acquire` load of `head`: our slot reads happen-before its next writes.
        self.ring.head.0.store(self.head, Ordering::Release);
    }

    /// Moves the item out of the slot `offset` places after `head`.
    ///
    /// # Safety
    /// That slot must hold an item (`offset < available`, checked against a loaded `tail`), and it must be published
    /// as read before the ring reads it again (it is no longer initialized after this).
    #[inline(always)]
    unsafe fn read(&self, offset: usize) -> T {
        let slot = &self.ring.slots[self.head.wrapping_add(offset) & Ring::<T, N>::MASK];
        // SAFETY: the caller guarantees the slot holds an item, whose write happens-before this read (the `Acquire`
        // load of `tail`); the producer will not write it until we publish a `head` past it.
        slot.with(|slot| unsafe { (*slot).assume_init_read() })
    }

    /// Items waiting, for a caller about to read up to `wanted` of them: at least `min(wanted, available now)` and at
    /// most `N`. Loads the producer's index only if the cached count is below `min(wanted, N)`, like the pop
    /// operations (a following `consume(k)` with `k` at most the result loads nothing).
    #[inline]
    pub fn available(&mut self, wanted: usize) -> usize {
        self.available_for(wanted)
    }

    /// Pops the oldest item, or `None` if the ring is empty.
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        if self.available_for(1) == 0 {
            return None;
        }
        // SAFETY: at least one item is available; it is published as read right after.
        let item = unsafe { self.read(0) };
        self.publish(1);
        Some(item)
    }

    /// Moves up to `out.len()` items into the front of `out`, oldest first, and returns how many; releases their slots
    /// at once. The caller owns the moved items (`out[..count]` is initialized).
    #[inline]
    #[must_use = "out[..count] holds the popped items"]
    pub fn pop_batch(&mut self, out: &mut [MaybeUninit<T>]) -> usize {
        let count = self.available_for(out.len()).min(out.len());
        if count == 0 {
            return 0;
        }
        let start = self.head & Ring::<T, N>::MASK;
        let first = count.min(N - start);
        let out = out.as_mut_ptr().cast::<T>();
        // SAFETY: the `count` slots from `head` hold items (`count <= available`); `first` run to the end of the
        // array, the rest wrap to its start. `out` has room for `count` items and does not overlap the ring (it is a
        // `&mut`). The slots are published as read right after.
        unsafe {
            read_run(&self.ring.slots[start..start + first], out);
            read_run(&self.ring.slots[..count - first], out.add(first));
        }
        self.publish(count);
        count
    }

    /// Copies up to `out.len()` items into the front of `out`, oldest first, and returns how many; releases their
    /// slots at once.
    #[inline]
    #[must_use = "out[..count] holds the popped items"]
    pub fn pop_slice(&mut self, out: &mut [T]) -> usize
    where
        T: Copy,
    {
        // SAFETY: `MaybeUninit<T>` has `T`'s layout, and `pop_batch` only writes initialized `T`s, so `out` stays
        // initialized; `T: Copy`, so overwriting the old values drops nothing.
        let out = unsafe { &mut *(core::ptr::from_mut::<[T]>(out) as *mut [MaybeUninit<T>]) };
        self.pop_batch(out)
    }

    /// Passes up to `max` items, oldest first, to `f` and returns how many; releases their slots at once (also if `f`
    /// panics: the items it already received are gone from the ring).
    #[inline]
    pub fn consume(&mut self, max: usize, mut f: impl FnMut(T)) -> usize {
        let count = self.available_for(max).min(max);
        let mut batch = PopBatch { consumer: self, read: 0 };
        while batch.read < count {
            // SAFETY: `read < count <= available`; `batch` publishes the slot as read even if `f` unwinds, and the
            // count is bumped before `f` runs, so a moved-out item is never read or dropped again.
            let item = unsafe { batch.consumer.read(batch.read) };
            batch.read += 1;
            f(item);
        }
        count
    }

    /// The number of slots, `N`.
    pub const fn capacity(&self) -> usize {
        N
    }

    /// A snapshot of the number of items (exact for our side; the producer may have added more since).
    pub fn len(&self) -> usize {
        self.ring.tail.0.index.load(Ordering::Acquire).wrapping_sub(self.head)
    }

    /// A snapshot: whether a pop would return `None` now.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A snapshot: whether the ring is full.
    pub fn is_full(&self) -> bool {
        self.len() == N
    }
}

impl<T, const N: usize> fmt::Debug for Consumer<'_, T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Consumer").field("capacity", &N).field("head", &self.head).finish_non_exhaustive()
    }
}

/// Releases the slots of a [`Consumer::consume`] batch when dropped, also on unwind.
struct PopBatch<'c, 'a, T, const N: usize> {
    consumer: &'c mut Consumer<'a, T, N>,
    read: usize,
}

impl<T, const N: usize> Drop for PopBatch<'_, '_, T, N> {
    #[inline]
    fn drop(&mut self) {
        if self.read != 0 {
            self.consumer.publish(self.read);
        }
    }
}

/// Copies `items` into `slots` (same length).
///
/// # Safety
/// The slots must be free (owned by the producer).
#[inline(always)]
unsafe fn write_run<T: Copy>(slots: &[Slot<T>], items: &[T]) {
    debug_assert_eq!(slots.len(), items.len());
    #[cfg(not(loom))]
    // SAFETY: `Slot<T>` is `repr(transparent)` over `MaybeUninit<T>`, so the slots have the layout of `[T]`; they are
    // inside `UnsafeCell`s, so writing through a pointer derived from `&[Slot<T>]` is allowed, and the caller
    // guarantees no one else accesses them. `items` is a separate borrow, so the ranges do not overlap.
    unsafe {
        core::ptr::copy_nonoverlapping(items.as_ptr(), slots.as_ptr().cast::<T>().cast_mut(), items.len());
    }
    #[cfg(loom)]
    for (slot, item) in slots.iter().zip(items) {
        // SAFETY: as above, slot by slot.
        slot.with_mut(|slot| unsafe { slot.write(MaybeUninit::new(*item)) });
    }
}

/// Moves the items out of `slots` into `out` (room for `slots.len()` items).
///
/// # Safety
/// The slots must hold items owned by the consumer, which must then treat them as uninitialized; `out` must be valid
/// for `slots.len()` writes and not overlap the slots.
#[inline(always)]
unsafe fn read_run<T>(slots: &[Slot<T>], out: *mut T) {
    #[cfg(not(loom))]
    // SAFETY: the slots have the layout of `[T]` (see `write_run`) and hold initialized items; the caller guarantees
    // `out` is valid and disjoint. A bitwise copy moves the items.
    unsafe {
        core::ptr::copy_nonoverlapping(slots.as_ptr().cast::<T>(), out, slots.len());
    }
    #[cfg(loom)]
    for (i, slot) in slots.iter().enumerate() {
        // SAFETY: as above, slot by slot.
        slot.with(|slot| unsafe { out.add(i).write((*slot).assume_init_read()) });
    }
}

#[cfg(all(test, not(loom)))]
mod tests;

#[cfg(all(test, loom))]
mod loom_tests;
