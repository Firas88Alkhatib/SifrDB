//! TSC synchronization check across cores (roadmap 1.3), modelled on Linux's `check_tsc_warp`
//! (`arch/x86/kernel/tsc_sync.c`): every core repeatedly reads its TSC and compares it with the latest value any core
//! published, then publishes its own. A core's published value was read before it was published, and the reader's
//! own read is after it loads that value (`tsc::read` is `lfence; rdtsc`, and LFENCE waits for the load), so with
//! synchronized TSCs the reader's value is never smaller. A smaller value is a backwards step ("warp"); the check
//! records the largest one.
//!
//! Linux serializes the read-compare-publish step with a spin lock; here the publish is `fetch_max`, which keeps the
//! shared value monotonic without a lock, and the comparison stays valid for the same reason.
//!
//! Under KVM every vCPU reads the same host TSC (plus one VM-wide offset), so the warp is 0. Under TCG QEMU derives the
//! TSC from a host clock shared by all vCPUs. `WARP_TOLERANCE_NS` is the documented bound; above it `init` warns and
//! `time::now()` is only monotonic per core.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use spin::Once;

use super::{barrier::SpinBarrier, call::run_on_all};
use crate::{
    cpu::cpu_count,
    time::{self, Duration},
};

/// Largest backwards step accepted as "synchronized". Measured: 0 under KVM (shared host TSC) and under TCG. A
/// little slack for platforms whose firmware syncs TSCs only approximately; above it, cross-core time comparisons
/// are not trusted.
pub const WARP_TOLERANCE_NS: u64 = 1_000;
/// How long every core reads and publishes the TSC.
const WINDOW: Duration = Duration::from_millis(5);
/// How long a core waits for the others to start.
const START_TIMEOUT: Duration = Duration::from_secs(1);

/// The result of one warp check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TscWarp {
    /// The largest backwards step seen, in TSC ticks.
    pub max_warp_ticks: u64,
    /// Reads compared, over all cores.
    pub samples: u64,
    /// Cores that took part.
    pub cores: usize,
}

impl TscWarp {
    pub fn max_warp_ns(&self) -> u64 {
        let hz = time::tsc_hz().max(1);
        u64::try_from(u128::from(self.max_warp_ticks) * 1_000_000_000 / u128::from(hz)).unwrap_or(u64::MAX)
    }

    pub fn within_tolerance(&self) -> bool {
        self.max_warp_ns() <= WARP_TOLERANCE_NS
    }
}

/// The shared value on its own cache line (it is hammered by every core during the check).
#[repr(C, align(64))]
struct Shared {
    last: AtomicU64,
}

static LAST: Shared = Shared { last: AtomicU64::new(0) };
static MAX_WARP: AtomicU64 = AtomicU64::new(0);
static SAMPLES: AtomicU64 = AtomicU64::new(0);
static START: SpinBarrier = SpinBarrier::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The boot-time result (`check`).
static BOOT_RESULT: Once<TscWarp> = Once::new();

/// Test hook: CPU 1 reads its TSC this many ticks behind, so a test can check the check sees a warp.
#[cfg(test)]
static TEST_SKEW: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn read_tsc() -> u64 {
    let tsc = time::tsc::read();
    #[cfg(test)]
    if crate::cpu::get_cpu_id() == 1 {
        return tsc.wrapping_sub(TEST_SKEW.load(Ordering::Relaxed));
    }
    tsc
}

/// One core's part: wait for all cores, then read/compare/publish for `window_ticks`. Returns 1 if it took part.
fn worker(window_ticks: usize) -> u64 {
    let cores = cpu_count();
    if !START.wait(cores, START_TIMEOUT) {
        return 0;
    }
    let window_ticks = window_ticks as u64;
    let start = read_tsc();
    let (mut max_warp, mut samples) = (0u64, 0u64);
    loop {
        let prev = LAST.last.load(Ordering::Acquire);
        let now = read_tsc();
        max_warp = max_warp.max(prev.saturating_sub(now));
        LAST.last.fetch_max(now, Ordering::AcqRel);
        samples += 1;
        if now.wrapping_sub(start) > window_ticks {
            break;
        }
    }
    MAX_WARP.fetch_max(max_warp, Ordering::Relaxed);
    SAMPLES.fetch_add(samples, Ordering::Relaxed);
    1
}

/// Runs the warp check on every core at once (the caller included; every AP must serve calls). One check at a time.
pub fn measure() -> Result<TscWarp, &'static str> {
    if RUNNING.swap(true, Ordering::Acquire) {
        return Err("a TSC warp check is already running");
    }
    LAST.last.store(0, Ordering::Relaxed);
    MAX_WARP.store(0, Ordering::Relaxed);
    SAMPLES.store(0, Ordering::Relaxed);
    let window = usize::try_from(time::nanos_to_tsc(WINDOW)).unwrap_or(usize::MAX);
    let mut cores = 0;
    let result = run_on_all(worker, window, |_, took_part| cores += took_part as usize);
    RUNNING.store(false, Ordering::Release);
    result.map_err(|_| "a core did not run the TSC warp check")?;
    let expected = cpu_count();
    if cores != expected {
        // A core gave up at the start barrier; the barrier is broken, so no further checks.
        RUNNING.store(true, Ordering::Relaxed);
        return Err("not every core reached the TSC warp check");
    }
    Ok(TscWarp { max_warp_ticks: MAX_WARP.load(Ordering::Relaxed), samples: SAMPLES.load(Ordering::Relaxed), cores })
}

/// The boot-time check (from `smp::init`): measures once, logs the result, and warns if it is above tolerance.
pub fn check() -> Result<TscWarp, &'static str> {
    let warp = measure()?;
    BOOT_RESULT.call_once(|| warp);
    info!(
        "smp: TSC warp check on {} cores: max backwards step {} ticks ({} ns, tolerance {} ns) over {} reads",
        warp.cores,
        warp.max_warp_ticks,
        warp.max_warp_ns(),
        WARP_TOLERANCE_NS,
        warp.samples
    );
    if !warp.within_tolerance() {
        warn!("smp: the TSCs are not synchronized; time::now() is monotonic per core only, not across cores");
    }
    Ok(warp)
}

/// The result of the boot-time check, if it ran.
#[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
pub fn boot_result() -> Option<TscWarp> {
    BOOT_RESULT.get().copied()
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::Ordering;

    use super::{TEST_SKEW, WARP_TOLERANCE_NS, boot_result, measure};
    use crate::time::{self, Duration};

    /// Negative control: with CPU 1's TSC reads shifted 50 ms back (10× the window, so it shows even if CPU 1 runs long
    /// after the others under TCG with few host threads), the check must report a warp above tolerance, and never
    /// more than the skew.
    #[test_case]
    fn an_artificial_skew_on_one_core_is_detected() {
        let skew = time::nanos_to_tsc(Duration::from_millis(50));
        TEST_SKEW.store(skew, Ordering::Relaxed);
        let warp = measure();
        TEST_SKEW.store(0, Ordering::Relaxed);
        let warp = warp.expect("warp check failed");
        assert!(!warp.within_tolerance(), "a 50 ms skew went unnoticed: {warp:?}");
        assert!(warp.max_warp_ticks <= skew, "skew {skew} ticks, {warp:?}");
    }

    #[test_case]
    fn boot_time_warp_check_ran_on_every_core_within_tolerance() {
        let warp = boot_result().expect("the boot-time TSC warp check did not run");
        let cores = crate::cpu::CPU_MAP.get().expect("CPU map").len();
        assert!(cores >= 2, "no APs: the check is vacuous");
        assert_eq!(warp.cores, cores);
        assert!(warp.samples >= cores as u64, "too few reads: {warp:?}");
        assert!(warp.within_tolerance(), "TSC warp {} ns > {WARP_TOLERANCE_NS} ns: {warp:?}", warp.max_warp_ns());
    }

    #[test_case]
    fn warp_check_can_run_again() {
        let warp = measure().expect("warp check failed");
        assert!(warp.within_tolerance(), "TSC warp {} ns > {WARP_TOLERANCE_NS} ns: {warp:?}", warp.max_warp_ns());
    }
}
