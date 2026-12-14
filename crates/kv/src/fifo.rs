//! [`Fifo`]: the offset bookkeeping of a ring arena whose allocations are freed in the order they were made (the
//! kernel's per-connection arena of request bytes lent to other cores: requests retire in order). No memory of its
//! own: it hands out ranges of `0..cap`.
//!
//! Live ranges are `[head, tail)` (not wrapped) or `[head, wrap) ∪ [0, tail)` (wrapped; freeing the last range before
//! the wrap moves `head` to 0). An allocation that does not fit after `tail` starts at 0 if it fits before `head`.
//! Every live range is non-empty, so `tail != head` while anything is live and the two states are told apart by
//! `tail < head`.

/// Ranges are multiples of this (so a range can start with an aligned record).
pub const FIFO_ALIGN: usize = 8;

/// A FIFO range allocator over `0..cap` (module docs).
#[derive(Clone, Debug)]
pub struct Fifo {
    cap: usize,
    head: usize,
    tail: usize,
    /// While wrapped: where the ranges before the wrap end (freeing the one ending here unwraps).
    wrap: usize,
    live: usize,
}

impl Fifo {
    /// An empty allocator over `0..cap` (`cap` is rounded down to [`FIFO_ALIGN`]).
    pub const fn new(cap: usize) -> Fifo {
        Fifo { cap: cap / FIFO_ALIGN * FIFO_ALIGN, head: 0, tail: 0, wrap: 0, live: 0 }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Ranges allocated and not freed.
    pub fn live(&self) -> usize {
        self.live
    }

    /// Whether `n` bytes could ever be allocated (with nothing live).
    pub fn fits(&self, n: usize) -> bool {
        n.checked_next_multiple_of(FIFO_ALIGN).is_some_and(|n| n <= self.cap)
    }

    /// A range of `n` bytes (rounded up to [`FIFO_ALIGN`], at least one unit): its start and end. `None` if it does
    /// not fit now (wait for frees, or [`fits`](Self::fits) says never).
    pub fn alloc(&mut self, n: usize) -> Option<(usize, usize)> {
        let n = n.max(1).checked_next_multiple_of(FIFO_ALIGN)?;
        if self.live == 0 {
            self.head = 0;
            self.tail = 0;
        }
        let start = if self.live == 0 || self.tail > self.head {
            // Not wrapped: after `tail`, else from 0 strictly before `head` (so `tail != head` stays true).
            if self.cap - self.tail >= n {
                self.tail
            } else if n < self.head {
                self.wrap = self.tail;
                0
            } else {
                return None;
            }
        } else if self.head - self.tail > n {
            // Wrapped: between `tail` and `head`, strictly before `head`.
            self.tail
        } else {
            return None;
        };
        self.tail = start + n;
        self.live += 1;
        Some((start, start + n))
    }

    /// Frees the oldest live range, which ends at `end` (as `alloc` returned it).
    pub fn free(&mut self, end: usize) {
        debug_assert!(self.live > 0, "kv: fifo free with nothing live");
        self.live = self.live.saturating_sub(1);
        if self.live == 0 {
            self.head = 0;
            self.tail = 0;
        } else if self.tail < self.head && end == self.wrap {
            // The last range before the wrap: the oldest left starts at 0.
            self.head = 0;
        } else {
            self.head = end;
        }
    }
}
