//! A reusable spin barrier for a fixed number of cores (cold paths: the TSC warp check, tests).

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::time::{self, Duration};

/// `n` cores call `wait(n, ..)`; all return once the last one arrives. Reusable: each round bumps `generation`. On its
/// own cache line, so it shares no line with unrelated data.
#[repr(C, align(64))]
pub struct SpinBarrier {
    arrived: AtomicUsize,
    generation: AtomicUsize,
}

impl SpinBarrier {
    pub const fn new() -> SpinBarrier {
        SpinBarrier { arrived: AtomicUsize::new(0), generation: AtomicUsize::new(0) }
    }

    /// Waits until `n` cores have called `wait` in this round, or `timeout`. Returns `false` on a timeout; the barrier
    /// is then broken (the late arrivals of that round never form a full round) and must not be used again.
    pub fn wait(&self, n: usize, timeout: Duration) -> bool {
        // Read before arriving: the round can only end after this core's `fetch_add` below.
        let generation = self.generation.load(Ordering::Acquire);
        if self.arrived.fetch_add(1, Ordering::AcqRel) + 1 == n {
            // Last one: reset for the next round, then release everybody (the release store publishes the reset).
            self.arrived.store(0, Ordering::Relaxed);
            self.generation.store(generation.wrapping_add(1), Ordering::Release);
            return true;
        }
        let ticks = time::nanos_to_tsc(timeout);
        let start = time::tsc::read();
        while self.generation.load(Ordering::Acquire) == generation {
            if time::tsc::read().wrapping_sub(start) > ticks {
                return false;
            }
            core::hint::spin_loop();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::SpinBarrier;
    use crate::time::Duration;

    #[test_case]
    fn a_single_core_round_passes_and_a_missing_core_times_out() {
        let barrier = SpinBarrier::new();
        for _ in 0..3 {
            assert!(barrier.wait(1, Duration::from_millis(1)));
        }
        let lonely = SpinBarrier::new();
        assert!(!lonely.wait(2, Duration::from_millis(1)), "a 2-core barrier passed with one core");
    }
}
