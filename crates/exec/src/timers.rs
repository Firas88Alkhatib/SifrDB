//! A fixed-capacity timer queue: an indexed binary min-heap of (deadline, insertion sequence).
//!
//! Why a heap and not a timing wheel: deadlines are exact (`u64` in the caller's unit, nanoseconds in the kernel), so a
//! timer never fires early and needs no rounding to a tick; `next_deadline` is the root, which is what the run loop
//! arms the one-shot LAPIC timer with; ties are FIFO by the insertion sequence; insert and cancel are `O(log N)` with
//! no cascading. A core holds at most a few hundred timers (one per sleeping task), so `log N` is under 10 steps, and
//! the whole structure is two small arrays with no allocation. A wheel pays off only with many thousands of timers
//! and coarse ticks.
//!
//! Entries live in a fixed array and never move; the heap is an array of entry indices, and each entry records its
//! heap position, so a timer can be cancelled (or its payload updated) by its [`TimerId`] in `O(log N)`. A
//! [`TimerId`] carries the entry's generation, so an id of a timer that already fired or was cancelled is ignored.

/// "No entry" in the free list.
const NONE: u16 = u16::MAX;

/// A timer in a [`TimerHeap`]: its entry and the entry's generation when it was inserted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerId {
    index: u16,
    generation: u32,
}

struct Entry<T> {
    deadline: u64,
    seq: u64,
    /// Bumped when the timer fires or is cancelled, so its id goes stale. Wraps after 2^32 reuses of one entry.
    generation: u32,
    /// Heap position while armed; next free entry while free.
    link: u16,
    /// `Some` while armed.
    payload: Option<T>,
}

/// Up to `N` timers, each with a deadline and a payload `T` (the kernel stores the `Waker` to call).
pub struct TimerHeap<T, const N: usize> {
    entries: [Entry<T>; N],
    /// Entry indices, a binary min-heap by (deadline, seq), the first `len` valid.
    heap: [u16; N],
    len: usize,
    free_head: u16,
    next_seq: u64,
}

impl<T, const N: usize> TimerHeap<T, N> {
    const CHECK: () = assert!(N > 0 && N < NONE as usize, "a timer heap holds 1..65535 timers");

    /// An empty heap. By value: for a large `N` build it in place ([`init_in_place`](Self::init_in_place)).
    pub fn new() -> Self {
        let mut place = core::mem::MaybeUninit::uninit();
        Self::init_in_place(&mut place);
        // SAFETY: `init_in_place` initialized every field.
        unsafe { place.assume_init() }
    }

    /// Initializes an empty heap in `place` without building it on the stack (the kernel's are several KiB).
    pub fn init_in_place(place: &mut core::mem::MaybeUninit<Self>) {
        let () = Self::CHECK;
        let p = place.as_mut_ptr();
        // SAFETY: `p` is valid for writes of `Self`; each field (each entry) is written once through a raw pointer,
        // without references to uninitialized memory. `heap` is plain `u16`s, so zero bytes are a valid value.
        unsafe {
            let entries = core::ptr::addr_of_mut!((*p).entries).cast::<Entry<T>>();
            for i in 0..N {
                let link = if i + 1 < N { (i + 1) as u16 } else { NONE };
                entries.add(i).write(Entry { deadline: 0, seq: 0, generation: 0, link, payload: None });
            }
            core::ptr::addr_of_mut!((*p).heap).write_bytes(0, 1);
            core::ptr::addr_of_mut!((*p).len).write(0);
            core::ptr::addr_of_mut!((*p).free_head).write(0);
            core::ptr::addr_of_mut!((*p).next_seq).write(0);
        }
    }

    /// Timers armed.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn capacity(&self) -> usize {
        N
    }

    /// Arms a timer for `deadline` carrying `payload`; hands the payload back if all `N` are armed.
    pub fn insert(&mut self, deadline: u64, payload: T) -> Result<TimerId, T> {
        let index = self.free_head;
        if index == NONE {
            return Err(payload);
        }
        let i = usize::from(index);
        let seq = self.next_seq;
        self.next_seq += 1;
        let entry = &mut self.entries[i];
        self.free_head = entry.link;
        entry.deadline = deadline;
        entry.seq = seq;
        entry.payload = Some(payload);
        let id = TimerId { index, generation: entry.generation };
        let pos = self.len;
        self.len += 1;
        self.place(pos, index);
        self.sift_up(pos);
        Ok(id)
    }

    /// Disarms timer `id` and returns its payload; `None` if it already fired or was cancelled.
    pub fn cancel(&mut self, id: TimerId) -> Option<T> {
        self.check(id)?;
        let pos = usize::from(self.entries[usize::from(id.index)].link);
        Some(self.remove_at(pos))
    }

    /// The payload of timer `id` (e.g. to replace its waker), if it is still armed.
    pub fn payload_mut(&mut self, id: TimerId) -> Option<&mut T> {
        self.check(id)?;
        self.entries[usize::from(id.index)].payload.as_mut()
    }

    /// The deadline of timer `id`, if it is still armed.
    pub fn deadline(&self, id: TimerId) -> Option<u64> {
        self.check(id).map(|()| self.entries[usize::from(id.index)].deadline)
    }

    /// The earliest deadline armed.
    #[inline]
    pub fn next_deadline(&self) -> Option<u64> {
        (self.len > 0).then(|| self.entries[usize::from(self.heap[0])].deadline)
    }

    /// Removes and returns the payload of the earliest timer if its deadline is `<= now`. Call repeatedly to expire
    /// every due timer, in deadline order (FIFO among equal deadlines).
    #[inline]
    pub fn pop_due(&mut self, now: u64) -> Option<T> {
        if self.next_deadline()? > now {
            return None;
        }
        Some(self.remove_at(0))
    }

    fn check(&self, id: TimerId) -> Option<()> {
        let entry = self.entries.get(usize::from(id.index))?;
        (entry.generation == id.generation && entry.payload.is_some()).then_some(())
    }

    fn key(&self, index: u16) -> (u64, u64) {
        let entry = &self.entries[usize::from(index)];
        (entry.deadline, entry.seq)
    }

    fn place(&mut self, pos: usize, index: u16) {
        self.heap[pos] = index;
        self.entries[usize::from(index)].link = pos as u16;
    }

    fn sift_up(&mut self, mut pos: usize) {
        let index = self.heap[pos];
        let key = self.key(index);
        while pos > 0 {
            let parent = (pos - 1) / 2;
            let above = self.heap[parent];
            if key >= self.key(above) {
                break;
            }
            self.place(pos, above);
            pos = parent;
        }
        self.place(pos, index);
    }

    fn sift_down(&mut self, mut pos: usize) {
        let index = self.heap[pos];
        let key = self.key(index);
        loop {
            let left = 2 * pos + 1;
            if left >= self.len {
                break;
            }
            let right = left + 1;
            let child =
                if right < self.len && self.key(self.heap[right]) < self.key(self.heap[left]) { right } else { left };
            if self.key(self.heap[child]) >= key {
                break;
            }
            self.place(pos, self.heap[child]);
            pos = child;
        }
        self.place(pos, index);
    }

    /// Removes the timer at heap position `pos`, frees its entry and returns its payload.
    fn remove_at(&mut self, pos: usize) -> T {
        let index = self.heap[pos];
        self.len -= 1;
        if pos != self.len {
            let last = self.heap[self.len];
            self.place(pos, last);
            if pos > 0 && self.key(last) < self.key(self.heap[(pos - 1) / 2]) {
                self.sift_up(pos);
            } else {
                self.sift_down(pos);
            }
        }
        let entry = &mut self.entries[usize::from(index)];
        entry.generation = entry.generation.wrapping_add(1);
        entry.link = self.free_head;
        self.free_head = index;
        // `check`ed (cancel) or a heap member (pop_due): armed, so `Some`.
        entry.payload.take().expect("an armed timer has a payload")
    }
}

impl<T, const N: usize> Default for TimerHeap<T, N> {
    fn default() -> Self {
        Self::new()
    }
}
