//! Single-threaded unit tests and the proptest model check. Run under miri too (`cargo miri test -p spsc-ring`); proptest
//! is skipped there (too slow, and it persists failures to files, which miri's isolation forbids).

use std::{
    mem::MaybeUninit,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::*;

/// Starting indices that put the wrap of `usize` inside the first few operations.
const NEAR_WRAP: [usize; 3] = [usize::MAX, usize::MAX - 3, usize::MAX - 8];

#[test]
fn empty_and_full_boundaries() {
    let ring: Ring<u32, 4> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    assert!(ring.is_empty() && tx.is_empty() && rx.is_empty());
    assert_eq!((ring.len(), ring.capacity(), tx.capacity(), rx.capacity()), (0, 4, 4, 4));
    assert_eq!(rx.try_pop(), None);
    for i in 0..4 {
        assert_eq!(tx.try_push(i), Ok(()));
        assert_eq!((ring.len(), tx.len(), rx.len()), (i as usize + 1, i as usize + 1, i as usize + 1));
    }
    assert!(ring.is_full() && tx.is_full() && rx.is_full());
    assert_eq!(tx.try_push(99), Err(99));
    assert_eq!(rx.try_pop(), Some(0));
    assert!(!tx.is_full());
    assert_eq!(tx.try_push(4), Ok(()));
    assert_eq!(tx.try_push(5), Err(5));
    for i in 1..5 {
        assert_eq!(rx.try_pop(), Some(i));
    }
    assert_eq!(rx.try_pop(), None);
    assert!(ring.is_empty());
}

#[test]
fn capacity_one_ring_works() {
    let ring: Ring<u8, 1> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    for i in 0..10 {
        assert_eq!(tx.try_push(i), Ok(()));
        assert_eq!(tx.try_push(i), Err(i));
        assert_eq!(rx.try_pop(), Some(i));
        assert_eq!(rx.try_pop(), None);
    }
}

#[test]
fn fifo_order_over_many_laps() {
    let ring: Ring<u64, 8> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    let (mut next_in, mut next_out) = (0u64, 0u64);
    for round in 0..100 {
        // Alternate fill levels so head and tail land on every slot.
        for _ in 0..(round % 8) + 1 {
            if tx.try_push(next_in).is_ok() {
                next_in += 1;
            }
        }
        for _ in 0..(round % 5) + 1 {
            if let Some(v) = rx.try_pop() {
                assert_eq!(v, next_out);
                next_out += 1;
            }
        }
    }
    while let Some(v) = rx.try_pop() {
        assert_eq!(v, next_out);
        next_out += 1;
    }
    assert_eq!(next_in, next_out);
}

#[test]
fn indices_wrap_past_usize_max() {
    for start in NEAR_WRAP {
        let ring: Ring<usize, 4> = Ring::starting_at(start);
        let (mut tx, mut rx) = ring.split().unwrap();
        for lap in 0..6 {
            assert_eq!(tx.push_slice(&[lap, lap + 1, lap + 2]), 3);
            assert_eq!(tx.try_push(lap + 3), Ok(()));
            assert!(tx.is_full() && ring.is_full());
            assert_eq!(tx.try_push(0), Err(0));
            assert_eq!(rx.try_pop(), Some(lap));
            let mut out = [0; 4];
            assert_eq!(rx.pop_slice(&mut out), 3);
            assert_eq!(out[..3], [lap + 1, lap + 2, lap + 3]);
            assert!(rx.is_empty() && ring.is_empty());
        }
    }
}

#[test]
fn push_slice_writes_what_fits_and_wraps() {
    let ring: Ring<u32, 8> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.push_slice(&[]), 0);
    assert_eq!(tx.push_slice(&[0, 1, 2, 3, 4, 5]), 6);
    // Two free slots left: a longer slice is cut.
    assert_eq!(tx.push_slice(&[6, 7, 8, 9]), 2);
    assert_eq!(tx.push_slice(&[10]), 0);
    let mut out = [0; 5];
    assert_eq!(rx.pop_slice(&mut out), 5);
    assert_eq!(out, [0, 1, 2, 3, 4]);
    // Tail is at slot 0 of the second lap, head at 5: this write is contiguous, the next one wraps.
    assert_eq!(tx.push_slice(&[8, 9, 10]), 3);
    let mut out = [0; 8];
    assert_eq!(rx.pop_slice(&mut out), 6);
    assert_eq!(out[..6], [5, 6, 7, 8, 9, 10]);
    // Head and tail at slot 3: a full-capacity write runs to the end of the array, then wraps.
    assert_eq!(tx.push_slice(&[20, 21, 22, 23, 24, 25, 26, 27, 28]), 8);
    let mut out = [0; 8];
    assert_eq!(rx.pop_slice(&mut out), 8);
    assert_eq!(out, [20, 21, 22, 23, 24, 25, 26, 27]);
}

#[test]
fn push_iter_stops_when_full_and_leaves_the_rest_in_the_iterator() {
    let ring: Ring<String, 4> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.push_iter(["a".to_owned()]), 1);
    let mut items = ["b", "c", "d", "e", "f"].map(str::to_owned).into_iter();
    assert_eq!(tx.push_iter(&mut items), 3);
    // Nothing was pulled and dropped beyond the free slots.
    assert_eq!(items.next().as_deref(), Some("e"));
    assert_eq!(tx.push_iter(&mut items), 0);
    assert_eq!(items.next().as_deref(), Some("f"));
    assert_eq!(rx.try_pop().as_deref(), Some("a"));
    // The cached head said full; push_iter refreshes it once.
    assert_eq!(tx.push_iter(["g".to_owned(), "h".to_owned()]), 1);
    let mut got = Vec::new();
    assert_eq!(rx.consume(usize::MAX, |s| got.push(s)), 4);
    assert_eq!(got, ["b", "c", "d", "g"]);
}

#[test]
fn pop_batch_moves_items_out_across_the_wrap() {
    let ring: Ring<Box<u32>, 4> = Ring::starting_at(usize::MAX - 1);
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.push_iter((0..4).map(Box::new)), 4);
    let mut out = [const { MaybeUninit::<Box<u32>>::uninit() }; 3];
    assert_eq!(rx.pop_batch(&mut out), 3);
    // SAFETY: `pop_batch` initialized the first 3.
    let got: Vec<u32> = out.iter_mut().map(|b| *unsafe { b.assume_init_read() }).collect();
    assert_eq!(got, [0, 1, 2]);
    assert_eq!(rx.pop_batch(&mut []), 0);
    assert_eq!(tx.push_iter((4..7).map(Box::new)), 3);
    let mut out = [const { MaybeUninit::<Box<u32>>::uninit() }; 8];
    assert_eq!(rx.pop_batch(&mut out), 4);
    // SAFETY: as above, 4 items.
    let got: Vec<u32> = out[..4].iter_mut().map(|b| *unsafe { b.assume_init_read() }).collect();
    assert_eq!(got, [3, 4, 5, 6]);
    assert_eq!(rx.pop_batch(&mut out), 0);
}

#[test]
fn consume_respects_max_and_order() {
    let ring: Ring<u32, 8> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(rx.consume(4, |_| panic!("empty ring")), 0);
    assert_eq!(tx.push_slice(&[1, 2, 3, 4, 5]), 5);
    let mut got = Vec::new();
    assert_eq!(rx.consume(0, |v| got.push(v)), 0);
    assert_eq!(rx.consume(2, |v| got.push(v)), 2);
    assert_eq!(rx.consume(10, |v| got.push(v)), 3);
    assert_eq!(got, [1, 2, 3, 4, 5]);
    assert!(rx.is_empty());
}

/// Counts its drops in a shared counter.
struct Counted<'a>(&'a AtomicUsize);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn dropping_the_ring_drops_leftover_items_once() {
    for start in [0, usize::MAX - 1] {
        let drops = AtomicUsize::new(0);
        {
            let ring: Ring<Counted<'_>, 4> = Ring::starting_at(start);
            let (mut tx, mut rx) = ring.split().unwrap();
            for _ in 0..4 {
                assert!(tx.try_push(Counted(&drops)).is_ok());
            }
            // A rejected item comes back to the caller, who drops it.
            drop(tx.try_push(Counted(&drops)));
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            drop(rx.try_pop());
            assert_eq!(drops.load(Ordering::Relaxed), 2);
            assert!(tx.try_push(Counted(&drops)).is_ok());
            // Four items left (across the wrap when `start` is near the top).
        }
        assert_eq!(drops.load(Ordering::Relaxed), 6);
    }
}

#[test]
fn consume_publishes_taken_items_when_the_callback_panics() {
    let drops = AtomicUsize::new(0);
    {
        let ring: Ring<Counted<'_>, 4> = Ring::new();
        let (mut tx, mut rx) = ring.split().unwrap();
        assert_eq!(tx.push_iter((0..4).map(|_| Counted(&drops))), 4);
        let mut seen = 0;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.consume(4, |item| {
                seen += 1;
                if seen == 2 {
                    panic!("callback failure");
                }
                drop(item);
            })
        }));
        assert!(result.is_err());
        // Both items reached the callback and were dropped there (the second while unwinding); they left the ring.
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert_eq!(rx.len(), 2);
    }
    // The ring dropped the remaining two, and only those.
    assert_eq!(drops.load(Ordering::Relaxed), 4);
}

#[test]
fn push_iter_publishes_written_items_when_the_iterator_panics() {
    let ring: Ring<u32, 8> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tx.push_iter((0..5).map(|i| if i == 3 { panic!("iterator failure") } else { i }))
    }));
    assert!(result.is_err());
    let mut out = [0; 8];
    assert_eq!(rx.pop_slice(&mut out), 3);
    assert_eq!(out[..3], [0, 1, 2]);
    assert_eq!(tx.try_push(7), Ok(()));
    assert_eq!(rx.try_pop(), Some(7));
}

#[test]
fn split_succeeds_only_once() {
    let ring: Ring<u8, 2> = Ring::new();
    {
        let _handles = ring.split().expect("first split");
        assert!(ring.split().is_none());
    }
    // Dropping the handles does not allow a second producer later.
    assert!(ring.split().is_none());
}

#[test]
fn zero_sized_items() {
    let ring: Ring<(), 4> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.push_slice(&[(); 6]), 4);
    assert_eq!(tx.try_push(()), Err(()));
    let mut out = [(); 3];
    assert_eq!(rx.pop_slice(&mut out), 3);
    assert_eq!(rx.try_pop(), Some(()));
    assert_eq!(rx.try_pop(), None);
}

#[test]
fn init_in_place_ignores_previous_memory_contents() {
    let mut place = MaybeUninit::<Ring<Box<u64>, 8>>::uninit();
    // SAFETY: writing bytes into a `MaybeUninit` is always allowed; garbage mimics a reused allocation.
    unsafe { place.as_mut_ptr().cast::<u8>().write_bytes(0xA5, size_of::<Ring<Box<u64>, 8>>()) };
    let ring = Ring::init_in_place(&mut place);
    assert!(ring.is_empty());
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.push_iter((0..10).map(Box::new)), 8);
    assert_eq!(rx.try_pop().as_deref(), Some(&0));
    // SAFETY: `init_in_place` initialized it; dropping it drops the 7 remaining boxes (miri checks for leaks).
    unsafe { place.assume_init_drop() };
}

#[test]
fn a_ring_can_be_a_static() {
    static RING: Ring<u64, 16> = Ring::new();
    let (mut tx, mut rx) = RING.split().unwrap();
    assert_eq!(tx.try_push(42), Ok(()));
    assert_eq!(rx.try_pop(), Some(42));
}

#[test]
fn layout_keeps_indices_on_separate_line_pairs() {
    let ring: Ring<u8, 4> = Ring::new();
    let base = core::ptr::from_ref(&ring).addr();
    let tail = core::ptr::from_ref(&ring.tail).addr() - base;
    let head = core::ptr::from_ref(&ring.head).addr() - base;
    let slots = core::ptr::from_ref(&ring.slots).addr() - base;
    let split = core::ptr::from_ref(&ring.tail.0.split).addr() - base;
    assert_eq!(align_of::<Ring<u8, 4>>(), INDEX_ALIGN);
    assert_eq!((tail, head), (0, INDEX_ALIGN));
    // The split flag shares the producer's block, not the slots' first line.
    assert!(split < INDEX_ALIGN);
    assert_eq!(slots, 2 * INDEX_ALIGN);
}

#[test]
fn cache_line_sized_items_each_fill_exactly_one_line() {
    #[derive(Clone, Copy)]
    #[repr(align(64))]
    struct Line([u8; 64]);
    let ring: Ring<Line, 8> = Ring::new();
    let base = core::ptr::from_ref(&ring).addr();
    assert_eq!(base % INDEX_ALIGN, 0);
    for (i, slot) in ring.slots.iter().enumerate() {
        let addr = core::ptr::from_ref(slot).addr();
        assert_eq!(addr % 64, 0, "slot {i} straddles two lines");
        assert_eq!(addr - base, 2 * INDEX_ALIGN + 64 * i);
    }
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.push_slice(&[Line([7; 64]); 3]), 3);
    assert_eq!(rx.try_pop().map(|l| l.0[63]), Some(7));
}

/// A request above `N` is clamped to `N`: a batch loads the other side's index only when its cache shows fewer than
/// `min(request, N)`, and then once per call.
#[test]
fn oversized_batches_reload_only_when_the_cache_cannot_cover_n() {
    let ring: Ring<u32, 4> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    // The producer's cache knows all 4 slots are free: requests of 100 and of "unbounded" items do not load `head`.
    assert_eq!(tx.push_slice(&[1; 100]), 4);
    assert_eq!(tx.refreshes, 0);
    // The consumer's cache shows 0 < min(MAX, 4): one load, which sees all 4; it takes one of them.
    assert_eq!(rx.pop_slice(&mut [0; 1]), 1);
    assert_eq!(rx.refreshes, 1);
    // 3 cached: requests up to 3 are served from the cache, whatever the slice length beyond that would be.
    assert_eq!(rx.consume(3, |_| {}), 3);
    assert_eq!(rx.refreshes, 1);
    // The producer's cache says full: one load per oversized call, never more.
    assert_eq!(tx.push_iter(core::iter::repeat_n(2, 1000)), 4);
    assert_eq!(tx.refreshes, 1);
    assert_eq!(tx.push_slice(&[3; 1000]), 0);
    assert_eq!(tx.refreshes, 2);
    // Consumer: 0 cached < 4, one load, takes all 4 with an unbounded request.
    assert_eq!(rx.consume(usize::MAX, |_| {}), 4);
    assert_eq!(rx.refreshes, 2);
    let mut out = [MaybeUninit::uninit(); 64];
    assert_eq!(rx.pop_batch(&mut out), 0);
    assert_eq!(rx.refreshes, 3);
    // The producer's cache shows 0 free (stale); the ring is empty: one load, then a full write.
    assert_eq!(tx.push_slice(&[4; 64]), 4);
    assert_eq!(tx.refreshes, 3);
    // The consumer drains it with one load; a full ring cached by the consumer would serve an oversized request
    // without one (the producer-side case above shows that path).
    assert_eq!(rx.consume(usize::MAX, |_| {}), 4);
    assert_eq!(rx.refreshes, 4);
}

#[test]
fn debug_output_does_not_need_debug_items() {
    struct Opaque;
    let ring: Ring<Opaque, 2> = Ring::new();
    let (mut tx, rx) = ring.split().unwrap();
    assert!(tx.try_push(Opaque).is_ok());
    assert_eq!(format!("{ring:?}"), "Ring { capacity: 2, len: 1, .. }");
    assert_eq!(format!("{tx:?}"), "Producer { capacity: 2, tail: 1, .. }");
    assert_eq!(format!("{rx:?}"), "Consumer { capacity: 2, head: 0, .. }");
}

/// Compile-time checks of the handle auto traits.
#[allow(dead_code)]
fn handles_are_send() {
    fn send<S: Send>() {}
    send::<Producer<'static, Box<u8>, 4>>();
    send::<Consumer<'static, Box<u8>, 4>>();
    fn sync<S: Sync>() {}
    sync::<Ring<Box<u8>, 4>>();
}

/// A zero-sized item that counts its drops in a static (each test that uses it has its own counter type, so tests
/// running in parallel do not share counts).
macro_rules! zst_counter {
    ($name:ident, $counter:ident) => {
        static $counter: AtomicUsize = AtomicUsize::new(0);
        struct $name;
        impl Drop for $name {
            fn drop(&mut self) {
                $counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
}

#[test]
fn zero_sized_items_with_drop_are_dropped_once() {
    zst_counter!(Zst, ZST_DROPS);
    assert_eq!(size_of::<Zst>(), 0);
    for start in [0, usize::MAX - 1] {
        ZST_DROPS.store(0, Ordering::Relaxed);
        {
            let ring: Ring<Zst, 4> = Ring::starting_at(start);
            let (mut tx, mut rx) = ring.split().unwrap();
            assert_eq!(tx.push_iter((0..6).map(|_| Zst)), 4);
            // The iterator was not advanced past the free slots: nothing was created and dropped.
            assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 0);
            assert!(tx.try_push(Zst).is_err());
            assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 1);
            let mut out = [const { MaybeUninit::<Zst>::uninit() }; 2];
            assert_eq!(rx.pop_batch(&mut out), 2);
            // SAFETY: `pop_batch` initialized both.
            out.iter_mut().for_each(|z| unsafe { z.assume_init_drop() });
            assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 3);
            assert_eq!(rx.consume(1, drop), 1);
            assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 4);
            assert_eq!(tx.push_iter([Zst, Zst]), 2);
            assert_eq!(ring.len(), 3);
        }
        // The ring dropped its 3 leftovers.
        assert_eq!(ZST_DROPS.load(Ordering::Relaxed), 7);
    }
}

/// A 256-byte item: batch copies must count items, not bytes, and keep every byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Big([u64; 32]);

impl Big {
    fn new(seed: u64) -> Self {
        Self(core::array::from_fn(|i| seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ i as u64))
    }
}

#[test]
fn large_items_survive_batches_across_the_wrap() {
    assert_eq!(size_of::<Big>(), 256);
    let ring: Ring<Big, 8> = Ring::starting_at(usize::MAX - 2);
    let (mut tx, mut rx) = ring.split().unwrap();
    let mut next = 0;
    let mut expected = 0;
    for round in 0..20 {
        let items: Vec<Big> = (next..next + 1 + round % 8).map(Big::new).collect();
        let written = tx.push_slice(&items);
        assert_eq!(written, items.len().min(8 - ring.len() + written));
        next += written as u64;
        let mut out = vec![Big([0; 32]); 1 + (round as usize * 3) % 8];
        let read = rx.pop_slice(&mut out);
        for item in &out[..read] {
            assert_eq!(*item, Big::new(expected));
            expected += 1;
        }
        // Slots the batch did not fill are untouched.
        assert!(out[read..].iter().all(|b| *b == Big([0; 32])));
    }
    while let Some(item) = rx.try_pop() {
        assert_eq!(item, Big::new(expected));
        expected += 1;
    }
    assert_eq!(expected, next);
    assert!(next > 20, "the loop moved items");
}

/// A large item with a destructor, moved by `pop_batch` and `consume`; leftovers are dropped by the ring.
#[test]
fn large_items_with_drop_are_moved_and_dropped_once() {
    struct BigDrop<'a> {
        data: [u64; 32],
        _counted: Counted<'a>,
    }
    let drops = AtomicUsize::new(0);
    {
        let ring: Ring<BigDrop<'_>, 4> = Ring::starting_at(usize::MAX);
        let (mut tx, mut rx) = ring.split().unwrap();
        assert_eq!(tx.push_iter((0..4).map(|i| BigDrop { data: [i; 32], _counted: Counted(&drops) })), 4);
        let mut out = [const { MaybeUninit::<BigDrop<'_>>::uninit() }; 3];
        assert_eq!(rx.pop_batch(&mut out), 3);
        for (i, slot) in out.iter_mut().enumerate() {
            // SAFETY: `pop_batch` initialized all 3; each is read once.
            let item = unsafe { slot.assume_init_read() };
            assert_eq!(item.data, [i as u64; 32]);
        }
        assert_eq!(drops.load(Ordering::Relaxed), 3);
        assert_eq!(tx.push_iter((4..7).map(|i| BigDrop { data: [i; 32], _counted: Counted(&drops) })), 3);
        let mut seen = Vec::new();
        assert_eq!(rx.consume(2, |item| seen.push(item.data[31])), 2);
        assert_eq!(seen, [3, 4]);
        assert_eq!(drops.load(Ordering::Relaxed), 5);
    }
    assert_eq!(drops.load(Ordering::Relaxed), 7);
}

/// `init_in_place` builds a ring far larger than the stack of the thread that builds it: a stack copy of the slots
/// would overflow (and abort the test binary).
#[test]
fn init_in_place_builds_a_ring_larger_than_the_stack() {
    // 1 MiB of slots (64 KiB under miri, which is slow to allocate) on a thread with a 64 KiB stack.
    const SLOTS: usize = if cfg!(miri) { 1 << 13 } else { 1 << 17 };
    const STACK: usize = 64 << 10;
    type Huge = Ring<u64, SLOTS>;
    assert!(size_of::<Huge>() >= SLOTS * 8 && (cfg!(miri) || size_of::<Huge>() > 8 * STACK));
    let worker = std::thread::Builder::new().stack_size(STACK).spawn(|| {
        let mut place = Box::<Huge>::new_uninit();
        let ring = Ring::init_in_place(&mut place);
        assert!(ring.is_empty());
        {
            let (mut tx, mut rx) = ring.split().unwrap();
            // Fill it, wrap once and drain, through the batch paths.
            let chunk: Vec<u64> = (0..1024).collect();
            let mut pushed = 0;
            while pushed < SLOTS {
                pushed += tx.push_slice(&chunk);
            }
            assert!(tx.is_full() && tx.push_slice(&chunk) == 0);
            let mut out = vec![0; 1000];
            assert_eq!(rx.pop_slice(&mut out), 1000);
            assert_eq!(tx.push_slice(&chunk), 1000);
            let mut total = 0;
            while rx.consume(usize::MAX, |_| total += 1) != 0 {}
            assert_eq!(total, SLOTS);
        }
        // SAFETY: `init_in_place` initialized it.
        drop(unsafe { place.assume_init() });
    });
    worker.unwrap().join().unwrap();
}

/// A panicking iterator in `push_iter` with owned items: the items it already yielded are in the ring (popped once,
/// later), none is dropped twice or leaked, and the producer keeps working.
#[test]
fn push_iter_panic_with_owned_items_neither_leaks_nor_double_drops() {
    for start in [0, usize::MAX - 1] {
        let drops = AtomicUsize::new(0);
        let created = AtomicUsize::new(0);
        {
            let ring: Ring<Counted<'_>, 4> = Ring::starting_at(start);
            let (mut tx, mut rx) = ring.split().unwrap();
            assert!(tx.try_push(Counted(&drops)).is_ok());
            created.fetch_add(1, Ordering::Relaxed);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tx.push_iter((0..3).map(|i| {
                    if i == 2 {
                        panic!("iterator failure");
                    }
                    created.fetch_add(1, Ordering::Relaxed);
                    Counted(&drops)
                }))
            }));
            assert!(result.is_err());
            assert_eq!(drops.load(Ordering::Relaxed), 0);
            assert_eq!((ring.len(), tx.len(), rx.len()), (3, 3, 3));
            assert!(tx.try_push(Counted(&drops)).is_ok());
            created.fetch_add(1, Ordering::Relaxed);
            assert!(tx.try_push(Counted(&drops)).is_err());
            assert_eq!(drops.load(Ordering::Relaxed), 1);
            assert_eq!(rx.consume(2, drop), 2);
            assert_eq!(drops.load(Ordering::Relaxed), 3);
        }
        assert_eq!(created.load(Ordering::Relaxed), 4);
        // 4 created and 1 rejected, all dropped exactly once.
        assert_eq!(drops.load(Ordering::Relaxed), 5);
    }
}

/// A callback that panics on the first item, then on the last one of a batch that crosses the end of the slot array:
/// the item it was given is gone from the ring, the others stay, everything is dropped once.
#[test]
fn consume_panic_on_first_and_last_item_of_a_wrapping_batch() {
    let drops = AtomicUsize::new(0);
    {
        let ring: Ring<Counted<'_>, 4> = Ring::starting_at(usize::MAX - 1);
        let (mut tx, mut rx) = ring.split().unwrap();
        assert_eq!(tx.push_iter((0..4).map(|_| Counted(&drops))), 4);
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.consume(4, |_item| panic!("first item"));
        }));
        assert!(first.is_err());
        assert_eq!((drops.load(Ordering::Relaxed), rx.len()), (1, 3));
        let mut calls = 0;
        let last = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.consume(3, |_item| {
                calls += 1;
                if calls == 3 {
                    panic!("last item");
                }
            });
        }));
        assert!(last.is_err());
        assert_eq!((calls, drops.load(Ordering::Relaxed), rx.len()), (3, 4, 0));
        // The freed slots are reusable.
        assert_eq!(tx.push_iter((0..4).map(|_| Counted(&drops))), 4);
    }
    assert_eq!(drops.load(Ordering::Relaxed), 8);
}

/// The cached index is refreshed when it is short, from the other side's index: after the consumer frees slots, every
/// batch operation sees all of them in one call, and the consumer sees everything the producer published.
#[test]
fn batches_refresh_a_stale_cache_and_see_the_whole_ring() {
    let ring: Ring<u32, 8> = Ring::starting_at(usize::MAX - 4);
    let (mut tx, mut rx) = ring.split().unwrap();
    for round in 0..4u32 {
        // Full, as far as the producer's cache knows.
        assert_eq!(tx.push_slice(&[round; 8]), 8);
        let mut out = [0; 8];
        assert_eq!(rx.pop_slice(&mut out), 8);
        // The cache still says full; the real ring is empty.
        assert_eq!(tx.push_iter(core::iter::repeat_n(round, 9)), 8);
        assert_eq!(rx.consume(8, |_| {}), 8);
        assert_eq!(tx.push_slice(&[round; 3]), 3);
        // The consumer's cache says empty; 3 are there.
        let mut out = [MaybeUninit::uninit(); 8];
        assert_eq!(rx.pop_batch(&mut out), 3);
        assert_eq!(tx.push_slice(&[round; 8]), 8);
        assert_eq!(rx.pop_slice(&mut [0; 8]), 8);
    }
}

#[cfg(not(miri))]
mod model {
    use std::{cell::RefCell, collections::VecDeque, panic::AssertUnwindSafe};

    use proptest::prelude::*;

    use super::*;

    /// Batch sizes go a little past the largest capacity tested.
    const MAX_BATCH: usize = 11;

    #[derive(Clone, Debug)]
    enum Op {
        Push,
        Pop,
        PushSlice(usize),
        PushIter(usize),
        PopSlice(usize),
        PopBatch(usize),
        Consume(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            Just(Op::Push),
            Just(Op::Pop),
            (0..=MAX_BATCH).prop_map(Op::PushSlice),
            (0..=MAX_BATCH).prop_map(Op::PushIter),
            (0..=MAX_BATCH).prop_map(Op::PopSlice),
            (0..=MAX_BATCH).prop_map(Op::PopBatch),
            (0..=MAX_BATCH).prop_map(Op::Consume),
        ]
    }

    /// Starting indices: 0, just below the wrap of `usize` (so the first ops cross it), or anywhere.
    fn start() -> impl Strategy<Value = usize> {
        prop_oneof![Just(0usize), (0..=2 * MAX_BATCH).prop_map(|k| usize::MAX - k), any::<usize>()]
    }

    /// Runs `ops` on a `Ring<u64, N>` starting at `start` and checks every result against a bounded `VecDeque`.
    fn check_against_vecdeque<const N: usize>(start: usize, ops: &[Op]) -> Result<(), TestCaseError> {
        let ring: Ring<u64, N> = Ring::starting_at(start);
        let (mut tx, mut rx) = ring.split().unwrap();
        let mut model = VecDeque::with_capacity(N);
        let mut next = 0u64;
        let mut fresh = |n: usize| -> Vec<u64> {
            (0..n)
                .map(|_| {
                    next += 1;
                    next
                })
                .collect()
        };
        for op in ops {
            match *op {
                Op::Push => {
                    let [item] = fresh(1)[..] else { unreachable!() };
                    let result = tx.try_push(item);
                    if model.len() < N {
                        prop_assert_eq!(result, Ok(()));
                        model.push_back(item);
                    } else {
                        prop_assert_eq!(result, Err(item));
                    }
                }
                Op::Pop => prop_assert_eq!(rx.try_pop(), model.pop_front()),
                Op::PushSlice(n) => {
                    let items = fresh(n);
                    let written = tx.push_slice(&items);
                    prop_assert_eq!(written, n.min(N - model.len()));
                    model.extend(&items[..written]);
                }
                Op::PushIter(n) => {
                    let items = fresh(n);
                    let mut iter = items.iter().copied();
                    let written = tx.push_iter(&mut iter);
                    prop_assert_eq!(written, n.min(N - model.len()));
                    model.extend(&items[..written]);
                    prop_assert_eq!(iter.next(), items.get(written).copied());
                }
                Op::PopSlice(n) => {
                    // A canary past what can be read checks that nothing is written beyond the count.
                    let mut out = vec![u64::MAX; n];
                    let read = rx.pop_slice(&mut out);
                    let expected: Vec<u64> = model.drain(..n.min(model.len())).collect();
                    prop_assert_eq!(&out[..read], &expected[..]);
                    prop_assert!(out[read..].iter().all(|&v| v == u64::MAX));
                }
                Op::PopBatch(n) => {
                    let mut out = vec![MaybeUninit::uninit(); n];
                    let read = rx.pop_batch(&mut out);
                    let expected: Vec<u64> = model.drain(..n.min(model.len())).collect();
                    // SAFETY: `pop_batch` initialized `out[..read]`.
                    let got: Vec<u64> = out[..read].iter().map(|v| unsafe { v.assume_init() }).collect();
                    prop_assert_eq!(got, expected);
                }
                Op::Consume(n) => {
                    let mut got = Vec::new();
                    let read = rx.consume(n, |v| got.push(v));
                    let expected: Vec<u64> = model.drain(..n.min(model.len())).collect();
                    prop_assert_eq!(read, expected.len());
                    prop_assert_eq!(got, expected);
                }
            }
            prop_assert_eq!(ring.len(), model.len());
            prop_assert_eq!((tx.len(), rx.len()), (model.len(), model.len()));
            prop_assert_eq!(
                (tx.is_full(), ring.is_full(), rx.is_full()),
                (model.len() == N, model.len() == N, model.len() == N)
            );
            prop_assert_eq!(
                (tx.is_empty(), ring.is_empty(), rx.is_empty()),
                (model.is_empty(), model.is_empty(), model.is_empty())
            );
        }
        Ok(())
    }

    proptest! {
        /// Any sequence of operations from both handles matches a bounded `VecDeque`, for the smallest capacities
        /// (where every batch is split or cut) and a larger one.
        #[test]
        fn matches_a_bounded_vecdeque_capacity_1(start in start(), ops in proptest::collection::vec(op(), 0..200)) {
            check_against_vecdeque::<1>(start, &ops)?;
        }

        #[test]
        fn matches_a_bounded_vecdeque_capacity_2(start in start(), ops in proptest::collection::vec(op(), 0..200)) {
            check_against_vecdeque::<2>(start, &ops)?;
        }

        #[test]
        fn matches_a_bounded_vecdeque_capacity_8(start in start(), ops in proptest::collection::vec(op(), 0..200)) {
            check_against_vecdeque::<8>(start, &ops)?;
        }
    }

    /// Operations on owned items, including a panicking `push_iter` iterator and `consume` callback.
    #[derive(Clone, Debug)]
    enum OwnedOp {
        Push,
        Pop,
        PushIter(usize),
        /// Push up to `.0` items; the iterator panics when asked for item number `.1`.
        PushIterPanic(usize, usize),
        PopBatch(usize),
        Consume(usize),
        /// Consume up to `.0` items; the callback panics on the item number `.1` it receives.
        ConsumePanic(usize, usize),
    }

    fn owned_op() -> impl Strategy<Value = OwnedOp> {
        prop_oneof![
            Just(OwnedOp::Push),
            Just(OwnedOp::Pop),
            (0..=MAX_BATCH).prop_map(OwnedOp::PushIter),
            (0..=MAX_BATCH, 0..=MAX_BATCH).prop_map(|(n, k)| OwnedOp::PushIterPanic(n, k)),
            (0..=MAX_BATCH).prop_map(OwnedOp::PopBatch),
            (0..=MAX_BATCH).prop_map(OwnedOp::Consume),
            (0..=MAX_BATCH, 0..=MAX_BATCH).prop_map(|(n, k)| OwnedOp::ConsumePanic(n, k)),
        ]
    }

    /// An owned item: its id, and a log of dropped ids.
    struct Tracked<'a> {
        id: u64,
        dropped: &'a RefCell<Vec<u64>>,
    }

    impl Drop for Tracked<'_> {
        fn drop(&mut self) {
            self.dropped.borrow_mut().push(self.id);
        }
    }

    const OWNED_CAP: usize = 4;

    proptest! {
        /// Owned items through every non-`Copy` operation, with panics in the middle of batches: the ring matches a
        /// bounded `VecDeque` of ids, and every item ever created is dropped exactly once (by the test, by a panic's
        /// unwinding, or by the ring when it is dropped).
        #[test]
        fn owned_items_match_the_model_and_drop_exactly_once(
            start in start(),
            ops in proptest::collection::vec(owned_op(), 0..120),
        ) {
            let dropped = RefCell::new(Vec::new());
            let mut created = 0u64;
            {
                let ring: Ring<Tracked<'_>, OWNED_CAP> = Ring::starting_at(start);
                let (mut tx, mut rx) = ring.split().unwrap();
                let mut model: VecDeque<u64> = VecDeque::new();
                let new_item = |created: &mut u64| {
                    *created += 1;
                    Tracked { id: *created, dropped: &dropped }
                };
                for op in &ops {
                    let room = OWNED_CAP - model.len();
                    match *op {
                        OwnedOp::Push => {
                            let item = new_item(&mut created);
                            let id = item.id;
                            match tx.try_push(item) {
                                Ok(()) => {
                                    prop_assert!(room > 0);
                                    model.push_back(id);
                                }
                                Err(back) => {
                                    prop_assert_eq!((room, back.id), (0, id));
                                }
                            }
                        }
                        OwnedOp::Pop => prop_assert_eq!(rx.try_pop().map(|t| t.id), model.pop_front()),
                        OwnedOp::PushIter(n) => {
                            let first = created + 1;
                            let written = tx.push_iter((0..n).map(|_| new_item(&mut created)));
                            prop_assert_eq!(written, n.min(room));
                            // Only the written items were taken from the iterator.
                            prop_assert_eq!(created, first - 1 + written as u64);
                            model.extend(first..first + written as u64);
                        }
                        OwnedOp::PushIterPanic(n, k) => {
                            let first = created + 1;
                            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                                tx.push_iter((0..n).map(|i| {
                                    if i == k {
                                        panic!("iterator failure");
                                    }
                                    new_item(&mut created)
                                }))
                            }));
                            // The iterator is asked for item `k` only if it has a slot for it.
                            let panics = k < n.min(room);
                            prop_assert_eq!(result.is_err(), panics);
                            let written = if panics { k } else { n.min(room) };
                            if let Ok(count) = result {
                                prop_assert_eq!(count, written);
                            }
                            prop_assert_eq!(created, first - 1 + written as u64);
                            model.extend(first..first + written as u64);
                        }
                        OwnedOp::PopBatch(n) => {
                            let mut out: Vec<MaybeUninit<Tracked<'_>>> = (0..n).map(|_| MaybeUninit::uninit()).collect();
                            let read = rx.pop_batch(&mut out);
                            // SAFETY: `pop_batch` initialized `out[..read]`; each is moved out once.
                            let got: Vec<u64> = out[..read].iter().map(|v| unsafe { v.assume_init_read() }.id).collect();
                            let expected: Vec<u64> = model.drain(..n.min(model.len())).collect();
                            prop_assert_eq!(got, expected);
                        }
                        OwnedOp::Consume(n) => {
                            let mut got = Vec::new();
                            let read = rx.consume(n, |t| got.push(t.id));
                            let expected: Vec<u64> = model.drain(..n.min(model.len())).collect();
                            prop_assert_eq!(read, expected.len());
                            prop_assert_eq!(got, expected);
                        }
                        OwnedOp::ConsumePanic(n, k) => {
                            let mut got = Vec::new();
                            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                                rx.consume(n, |t| {
                                    got.push(t.id);
                                    if got.len() == k + 1 {
                                        panic!("callback failure");
                                    }
                                })
                            }));
                            let available = n.min(model.len());
                            let panics = k < available;
                            prop_assert_eq!(result.is_err(), panics);
                            // The item the callback panicked on left the ring too.
                            let taken = if panics { k + 1 } else { available };
                            let expected: Vec<u64> = model.drain(..taken).collect();
                            prop_assert_eq!(got, expected);
                        }
                    }
                    prop_assert_eq!(ring.len(), model.len());
                    prop_assert_eq!((tx.len(), rx.len()), (model.len(), model.len()));
                    // Everything not in the ring was dropped, exactly once.
                    let mut gone = dropped.borrow().clone();
                    gone.sort_unstable();
                    let expect_gone: Vec<u64> = (1..=created).filter(|id| !model.contains(id)).collect();
                    prop_assert_eq!(gone, expect_gone);
                }
            }
            // Dropping the ring dropped the rest: every id exactly once.
            let mut all = dropped.into_inner();
            all.sort_unstable();
            prop_assert_eq!(all, (1..=created).collect::<Vec<_>>());
        }
    }
}

/// `free` and `available` report from the cache when it covers the request and load the other side's index only when
/// it does not; a `consume` of at most what `available` reported loads nothing more.
#[test]
fn free_and_available_load_the_other_index_only_when_the_cache_falls_short() {
    let ring: Ring<u32, 8> = Ring::new();
    let (mut tx, mut rx) = ring.split().unwrap();
    assert_eq!(tx.free(8), 8);
    assert_eq!(tx.refreshes, 0);
    assert_eq!(tx.push_slice(&[1, 2, 3, 4, 5]), 5);
    // Cached: 3 free. A request of up to 3 is answered from the cache, a larger one loads `head` (still 3).
    assert_eq!(tx.free(3), 3);
    assert_eq!(tx.refreshes, 0);
    assert_eq!(tx.free(4), 3);
    assert_eq!(tx.refreshes, 1);
    // The consumer's cache is empty: one load, which sees 5; then a consume of up to 5 loads nothing.
    assert_eq!(rx.available(1), 5);
    assert_eq!(rx.refreshes, 1);
    assert_eq!(rx.consume(5, |_| {}), 5);
    assert_eq!(rx.refreshes, 1);
    assert_eq!(rx.available(1), 0);
    assert_eq!(rx.refreshes, 2);
    // The producer's stale cache under-reports until a request it cannot cover.
    assert_eq!(tx.free(3), 3);
    assert_eq!(tx.free(8), 8);
    assert_eq!(tx.refreshes, 2);
    // `wanted` above `N` is clamped: a full cache answers without a load.
    assert_eq!(tx.free(usize::MAX), 8);
    assert_eq!(tx.refreshes, 2);
}
