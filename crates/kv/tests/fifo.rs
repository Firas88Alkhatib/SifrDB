//! `Fifo` against a model: random allocations and in-order frees; live ranges stay inside the capacity, never
//! overlap, are aligned and as long as asked; an allocation is refused only when no gap the ring rules allow holds it;
//! with nothing live everything that fits is granted.

use std::collections::VecDeque;

use kv::{Fifo, fifo::FIFO_ALIGN};
use proptest::prelude::*;

#[test]
fn wraps_and_resets() {
    let mut f = Fifo::new(64);
    assert_eq!(f.alloc(20), Some((0, 24)));
    assert_eq!(f.alloc(30), Some((24, 56)));
    assert_eq!(f.alloc(16), None, "8 left at the end, nothing before head 0");
    f.free(24);
    assert_eq!(f.alloc(16), Some((0, 16)), "wraps before head 24");
    assert_eq!(f.alloc(8), None, "exactly the gap up to head: refused (tail must stay below head)");
    f.free(56);
    assert_eq!(f.alloc(8), Some((16, 24)));
    f.free(16);
    f.free(24);
    assert_eq!(f.live(), 0);
    assert_eq!(f.alloc(64), Some((0, 64)), "empty: the whole capacity");
    assert_eq!(f.alloc(1), None);
    assert!(f.fits(64) && !f.fits(65) && !f.fits(usize::MAX));
    f.free(64);
    assert_eq!(f.alloc(0), Some((0, 8)), "at least one unit");
}

// Safe code with no `unsafe`: proptest's file persistence is not available under miri.
#[cfg(not(miri))]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn ranges_never_overlap(cap in 8usize..512, ops in prop::collection::vec((any::<bool>(), 0usize..200), 1..300)) {
        let mut f = Fifo::new(cap);
        let cap = f.capacity();
        let mut live: VecDeque<(usize, usize)> = VecDeque::new();
        for (free, n) in ops {
            if free && !live.is_empty() {
                let (_, end) = live.pop_front().unwrap();
                f.free(end);
            } else {
                match f.alloc(n) {
                    Some((s, e)) => {
                        let unit = n.max(1);
                        prop_assert!(e <= cap && s % FIFO_ALIGN == 0 && e - s >= unit && e - s < unit + FIFO_ALIGN);
                        for &(ls, le) in &live {
                            prop_assert!(e <= ls || s >= le, "[{s},{e}) overlaps [{ls},{le})");
                        }
                        live.push_back((s, e));
                    }
                    None => {
                        let need = n.max(1).next_multiple_of(FIFO_ALIGN);
                        prop_assert!(!live.is_empty() || need > cap, "refused {n} with nothing live");
                        // No allowed gap: after the newest range (up to the oldest or the end), or at 0 before the
                        // oldest.
                        if let (Some(&(hs, _)), Some(&(_, te))) = (live.front(), live.back()) {
                            let wrapped = te <= hs;
                            if wrapped {
                                prop_assert!(hs - te <= need, "a gap of {} at {te} refused {need}", hs - te);
                            } else {
                                let refused = cap - te < need && hs <= need;
                                prop_assert!(refused, "room refused: {live:?} cap {cap} need {need}");
                            }
                        }
                    }
                }
            }
            prop_assert_eq!(f.live(), live.len());
        }
    }
}
