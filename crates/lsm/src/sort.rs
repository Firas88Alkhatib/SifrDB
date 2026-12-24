//! A sort that runs in bounded steps: the kernel sorts a frozen hash memtable's entries for a flush without holding
//! its core for longer than one step, between which the core serves requests (a budget of 256 per step: p99 2.6 us
//! at 100k keys, 5.5 us at 1M, on the dev host; `tests/bench.rs`).
//!
//! A stable bottom-up merge sort of `Copy` items (pointers or indices into the frozen store) with a scratch array of
//! the same length: first insertion sort of runs of [`RUN`] items, then merge passes of doubling width, alternating
//! between the two arrays. One unit of a step's budget is one item placed by a merge, or one item of a run (an
//! insertion sort of [`RUN`] items does at most `RUN * (RUN - 1) / 2` comparisons, so 7.5 per item): a step costs at
//! most `budget + RUN` units. In all `n * (1 + ceil(log2(n / RUN)))` units.

use alloc::{collections::TryReserveError, vec::Vec};
use core::cmp::Ordering;

/// Items per insertion-sorted run.
pub const RUN: usize = 16;

/// Where the sort is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Insertion sorting runs; the next run starts here.
    Runs {
        at: usize,
    },
    /// Merging pairs of runs of `width` from `src` into the other array: the pair `lo..mid`, `mid..hi`, the next
    /// items `i` and `j` of each, `k` the next output slot.
    Merge {
        width: usize,
        lo: usize,
        i: usize,
        j: usize,
        k: usize,
    },
    Done,
}

/// The sort of a `Vec<T>` in steps ([module docs](self)).
#[derive(Debug)]
pub struct StepSort<T> {
    a: Vec<T>,
    b: Vec<T>,
    /// The merge reads `a` (else `b`).
    from_a: bool,
    phase: Phase,
}

impl<T: Copy> StepSort<T> {
    /// Takes the items and allocates the scratch array (`try_reserve`: a failure is an error, not an abort).
    pub fn new(items: Vec<T>) -> Result<Self, TryReserveError> {
        let mut b = Vec::new();
        b.try_reserve_exact(items.len())?;
        b.extend_from_slice(&items);
        let phase = if items.len() <= 1 { Phase::Done } else { Phase::Runs { at: 0 } };
        Ok(StepSort { a: items, b, from_a: true, phase })
    }

    pub fn len(&self) -> usize {
        self.a.len()
    }

    pub fn is_empty(&self) -> bool {
        self.a.is_empty()
    }

    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// Does at most about `budget` units of work (at least one run or item), ordering by `cmp` (the same order every
    /// step); `true` once sorted.
    pub fn step(&mut self, budget: usize, mut cmp: impl FnMut(&T, &T) -> Ordering) -> bool {
        let n = self.a.len();
        let mut left = budget.max(1);
        while left > 0 {
            match self.phase {
                Phase::Done => return true,
                Phase::Runs { at } => {
                    let end = (at + RUN).min(n);
                    insertion_sort(&mut self.a[at..end], &mut cmp);
                    left = left.saturating_sub(end - at);
                    self.phase = if end < n {
                        Phase::Runs { at: end }
                    } else if RUN >= n {
                        Phase::Done
                    } else {
                        Phase::Merge { width: RUN, lo: 0, i: 0, j: RUN.min(n), k: 0 }
                    };
                }
                Phase::Merge { width, lo, mut i, mut j, mut k } => {
                    let (src, dst) = if self.from_a { (&self.a, &mut self.b) } else { (&self.b, &mut self.a) };
                    let mid = (lo + width).min(n);
                    let hi = (lo + 2 * width).min(n);
                    let stop = (k + left).min(hi);
                    left -= stop - k;
                    while k < stop {
                        let take_left = j >= hi || (i < mid && cmp(&src[j], &src[i]) != Ordering::Less);
                        if take_left {
                            dst[k] = src[i];
                            i += 1;
                        } else {
                            dst[k] = src[j];
                            j += 1;
                        }
                        k += 1;
                    }
                    self.phase = if k < hi {
                        Phase::Merge { width, lo, i, j, k }
                    } else if hi < n {
                        let lo = hi;
                        Phase::Merge { width, lo, i: lo, j: (lo + width).min(n), k: lo }
                    } else {
                        self.from_a = !self.from_a;
                        let width = width * 2;
                        if width >= n {
                            Phase::Done
                        } else {
                            Phase::Merge { width, lo: 0, i: 0, j: width.min(n), k: 0 }
                        }
                    };
                }
            }
        }
        self.phase == Phase::Done
    }

    /// The sorted items once [`is_done`](Self::is_done), else `None`.
    pub fn sorted(&self) -> Option<&[T]> {
        self.is_done().then(|| if self.from_a { &self.a[..] } else { &self.b[..] })
    }

    /// The items: sorted once done, else in no particular order (the scratch array is dropped).
    pub fn into_vec(self) -> Vec<T> {
        if self.from_a { self.a } else { self.b }
    }
}

fn insertion_sort<T: Copy>(v: &mut [T], cmp: &mut impl FnMut(&T, &T) -> Ordering) {
    for i in 1..v.len() {
        let x = v[i];
        let mut j = i;
        while j > 0 && cmp(&x, &v[j - 1]) == Ordering::Less {
            v[j] = v[j - 1];
            j -= 1;
        }
        v[j] = x;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    #[test]
    fn sorts_in_bounded_steps_and_is_stable() {
        for n in [0usize, 1, 2, 15, 16, 17, 31, 32, 33, 100, 1000, 4097] {
            for budget in [1, 7, 64, 100_000] {
                // (key, original index): stability shows in the index order of equal keys.
                let items: Vec<(u32, u32)> =
                    (0..n as u32).map(|i| ((i.wrapping_mul(2_654_435_761u32)) % 50, i)).collect();
                let mut s = StepSort::new(items.clone()).unwrap();
                let mut steps = 0;
                let mut cmps = 0usize;
                loop {
                    let mut c = 0;
                    let done = s.step(budget, |a, b| {
                        c += 1;
                        a.0.cmp(&b.0)
                    });
                    // A step's comparisons stay within the documented bound.
                    assert!(c <= (budget + RUN) * RUN, "n {n} budget {budget}: {c} comparisons in one step");
                    cmps += c;
                    steps += 1;
                    if done {
                        break;
                    }
                    assert!(s.sorted().is_none());
                }
                let mut want = items;
                want.sort_by_key(|x| x.0);
                assert_eq!(s.sorted().unwrap(), &want[..], "n {n} budget {budget}");
                assert!(s.step(1, |a, b| a.0.cmp(&b.0)), "done stays done");
                if budget == 1 && n > RUN {
                    assert!(steps > n, "{steps} steps for {n} items at budget 1");
                }
                let _ = cmps;
                assert_eq!(s.into_vec(), want);
            }
        }
        assert!(StepSort::<u8>::new(vec![]).unwrap().is_empty());
    }
}
