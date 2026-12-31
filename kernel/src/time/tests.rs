//! In-QEMU tests of the clock and the LAPIC timer. Timing under nested virtualization (Hyper-V → KVM → guest) is
//! noisy: a VM exit costs microseconds and the host can deschedule the vCPU for milliseconds. So timing checks take the
//! median of several runs, and bounds are asymmetric where the mechanism can only be late (busy-wait, timer IRQs).

use core::sync::atomic::Ordering;

use x86_64::instructions::interrupts::without_interrupts;

use super::{
    Duration, Instant, PLAUSIBLE_LAPIC_TIMER_HZ, PLAUSIBLE_TSC_HZ, TscSource, busy_wait, calibrate_lapic_timer_hz,
    calibrate_tsc_hz, lapic_timer_hz, now, pm_timer, tsc_hz, tsc_source,
};
use crate::cpu::{
    idt::{TEST_TIMER_VECTOR, TIMER_VECTOR, test_timer_fired},
    per_cpu::{get_cpu_info, with_local_apic},
};

fn with_lapic<R>(f: impl FnOnce(&mut crate::cpu::lapic::LapicState) -> R) -> R {
    // SAFETY: tests run on the BSP after `per_cpu_init`, and `f` does not re-enter `with_local_apic`.
    unsafe { with_local_apic(f) }
}

/// Spins (interrupts enabled) until `done()` or `timeout`; returns `done()`.
fn wait_for(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = now() + timeout;
    while !done() {
        if now() > deadline {
            return done();
        }
        core::hint::spin_loop();
    }
    true
}

fn median_of<const N: usize>(mut run: impl FnMut() -> u64) -> u64 {
    let mut samples = [0; N];
    for s in &mut samples {
        *s = run();
    }
    timeconv::median(&mut samples).expect("N > 0")
}

#[test_case]
fn now_is_monotonic_over_100k_reads() {
    let first = now();
    assert!(first > Instant::ZERO, "now() is still zero: time::init did not run?");
    let mut prev = first;
    for i in 0..100_000 {
        let t = now();
        assert!(t >= prev, "now() went back at read {i}: {prev:?} -> {t:?}");
        prev = t;
    }
    assert!(prev > first, "now() did not advance over 100k reads");
}

#[test_case]
fn instant_arithmetic_with_now() {
    let a = now();
    busy_wait(Duration::from_millis(1));
    let b = now();
    let d = b - a;
    assert!(d >= Duration::from_millis(1), "busy_wait(1 ms) took {d:?}");
    assert_eq!(a + d, b);
    assert_eq!(b - d, a);
    assert_eq!(b.checked_duration_since(a), Some(d));
    assert_eq!(a - b, Duration::ZERO);
    assert_eq!(a.checked_duration_since(b), None);
}

/// `busy_wait(10 ms)` against the PM timer, which shares nothing with the TSC path. Median of 5 runs, interrupts off.
/// Bounds: −2%, because busy_wait can only be early by the TSC frequency error (≤ 1%, see the next test) plus PM
/// timer granularity and read latency (< 0.1%); +5%, because a busy-wait under nested KVM is stretched by host
/// preemption and the measuring port reads are VM exits; the median drops the runs where the host stepped in.
#[test_case]
fn busy_wait_10ms_matches_the_pm_timer() {
    let pm = pm_timer::get().expect("no PM timer");
    let target = Duration::from_millis(10);
    let measured_ns = median_of::<5>(|| {
        without_interrupts(|| {
            let start = pm.read();
            busy_wait(target);
            let end = pm.read();
            pm.delta_nanos(start, end)
        })
    });
    let target_ns = target.as_nanos() as u64;
    s_print!("(median {measured_ns} ns) ");
    assert!(
        measured_ns >= target_ns * 98 / 100 && measured_ns <= target_ns * 105 / 100,
        "busy_wait(10 ms) took {measured_ns} ns by the PM timer"
    );
}

/// The TSC frequency is plausible and agrees within 1% with a fresh PM-timer calibration. When it came from a CPUID
/// leaf this checks the leaf; when it came from the PM timer it checks the calibration is repeatable.
#[test_case]
fn tsc_hz_is_plausible_and_agrees_with_the_pm_timer() {
    let hz = tsc_hz();
    assert!(PLAUSIBLE_TSC_HZ.contains(&hz), "TSC frequency {hz} Hz");
    assert!(tsc_source().is_some());
    let pm = pm_timer::get().expect("no PM timer");
    let calibrated = calibrate_tsc_hz(pm).expect("PM timer calibration failed");
    let ppm = timeconv::relative_diff_ppm(hz, calibrated);
    s_print!("({hz} Hz vs PM timer {calibrated} Hz: {ppm} ppm) ");
    assert!(ppm <= 10_000, "TSC {hz} Hz ({:?}) vs PM timer {calibrated} Hz: {ppm} ppm", tsc_source());
    if tsc_source() == Some(TscSource::PmTimer) {
        // Nothing else to compare against.
        assert!(super::features().is_some_and(|f| f.hypervisor_timing.is_none() && f.cpuid15_tsc_hz.is_none()));
    }
}

/// The stored LAPIC timer frequency is plausible, and two more calibrations agree with each other and with it within 2%.
#[test_case]
fn lapic_timer_hz_is_plausible_and_repeatable() {
    let stored = lapic_timer_hz();
    assert!(PLAUSIBLE_LAPIC_TIMER_HZ.contains(&stored), "LAPIC timer {stored} Hz");
    let a = calibrate_lapic_timer_hz().expect("calibration failed");
    let b = calibrate_lapic_timer_hz().expect("calibration failed");
    s_print!("(stored {stored} Hz, calibrated {a} and {b} Hz) ");
    for (x, y) in [(a, b), (a, stored), (b, stored)] {
        let ppm = timeconv::relative_diff_ppm(x, y);
        assert!(ppm <= 20_000, "LAPIC timer calibrations {a}, {b}, stored {stored}: {x} vs {y} is {ppm} ppm");
    }
}

/// Runs `f` with `arm_oneshot` in TSC-deadline mode (`true`, only if supported) or count mode, then restores the mode.
/// Returns `None` (and skips `f`) if TSC-deadline mode was asked for but the CPU lacks it.
fn in_timer_mode<R>(deadline: bool, f: impl FnOnce() -> R) -> Option<R> {
    let native = with_lapic(|lapic| lapic.uses_tsc_deadline());
    if deadline && !native {
        return None;
    }
    with_lapic(|lapic| lapic.set_uses_tsc_deadline(deadline));
    let result = f();
    with_lapic(|lapic| lapic.set_uses_tsc_deadline(native));
    Some(result)
}

/// Arms a 5 ms one-shot on a test vector whose handler records `now()`; checks the handler ran once per arming, never
/// before the delay, and (median of 3) not much after it. Returns the median in ns.
///
/// Lower bound: in TSC-deadline mode the interrupt can't come before the deadline, so `elapsed ≥ 5 ms` (less 1 µs
/// for rounding); in count mode
/// it can be early by the LAPIC calibration error, so allow 2% (the repeatability bound above). Upper bound: 5 ms +
/// 2 ms; delivery goes through host hrtimers (L0 and L1 under nested KVM, QEMU timers under TCG), which add tens to
/// hundreds of µs, and the median drops a run where the host descheduled the vCPU.
fn check_oneshot(deadline_mode: bool) -> u64 {
    let delay = Duration::from_millis(5);
    // 1 µs of slack: `now()` and the TSC deadline each round down to whole ns / ticks.
    let min = if deadline_mode { delay } else { delay * 98 / 100 } - Duration::from_micros(1);
    let elapsed_ns = median_of::<3>(|| {
        let (count, _) = test_timer_fired();
        let start = without_interrupts(|| {
            let start = now();
            with_lapic(|lapic| lapic.arm_oneshot(TEST_TIMER_VECTOR, delay));
            start
        });
        assert!(wait_for(Duration::from_secs(1), || test_timer_fired().0 > count), "the one-shot never fired");
        let (after, fired_at) = test_timer_fired();
        assert_eq!(after, count + 1, "one arming fired more than once");
        let elapsed = fired_at - start;
        assert!(elapsed >= min, "fired after {elapsed:?}, before the {delay:?} delay");
        elapsed.as_nanos() as u64
    });
    let max = delay + Duration::from_millis(2);
    assert!(elapsed_ns <= max.as_nanos() as u64, "median one-shot latency {elapsed_ns} ns for a {delay:?} delay");
    // It stays one-shot: nothing more arrives.
    let (count, _) = test_timer_fired();
    busy_wait(Duration::from_millis(15));
    assert_eq!(test_timer_fired().0, count, "the one-shot fired again");
    elapsed_ns
}

#[test_case]
fn oneshot_timer_fires_after_the_delay_in_tsc_deadline_mode() {
    match in_timer_mode(true, || check_oneshot(true)) {
        Some(ns) => s_print!("(median {ns} ns) "),
        None => s_print!("(skipped: no TSC-deadline mode) "),
    }
}

#[test_case]
fn oneshot_timer_fires_after_the_delay_in_count_mode() {
    let ns = in_timer_mode(false, || check_oneshot(false)).expect("count mode always exists");
    s_print!("(median {ns} ns) ");
}

/// `disarm` cancels a pending one-shot, in both modes.
#[test_case]
fn disarm_cancels_a_pending_oneshot() {
    for deadline in [true, false] {
        in_timer_mode(deadline, || {
            let (count, _) = test_timer_fired();
            with_lapic(|lapic| {
                lapic.arm_oneshot(TEST_TIMER_VECTOR, Duration::from_millis(10));
                lapic.disarm();
            });
            busy_wait(Duration::from_millis(30));
            assert_eq!(test_timer_fired().0, count, "a disarmed timer fired (TSC-deadline mode: {deadline})");
        });
    }
}

/// A delay too long for a deadline (its TSC ticks saturate, and their sum with the TSC would wrap into the past) is
/// armed as a long one, in both modes: nothing fires in the next 30 ms. TSC-deadline mode is skipped where the CPU
/// lacks it (TCG).
#[test_case]
fn a_oneshot_centuries_away_does_not_fire_at_once() {
    let centuries = Duration::from_secs(300 * 365 * 86_400);
    for deadline in [true, false] {
        let ran = in_timer_mode(deadline, || {
            for delay in [Duration::MAX, centuries, Duration::from_secs(3600)] {
                let (count, _) = test_timer_fired();
                with_lapic(|lapic| lapic.arm_oneshot(TEST_TIMER_VECTOR, delay));
                busy_wait(Duration::from_millis(30));
                let (after, _) = test_timer_fired();
                with_lapic(|lapic| lapic.disarm());
                assert_eq!(
                    after, count,
                    "a one-shot {delay:?} away fired within 30 ms (TSC-deadline mode: {deadline})"
                );
            }
        });
        if ran.is_none() {
            s_print!("(TSC-deadline mode skipped) ");
        }
    }
}

/// A delay longer than the longest the timer is armed for fires at that clamp, early for its caller and not before
/// the clamp, in both modes (the clamp made 5 ms through the test hook; `MAX_ONESHOT` otherwise).
#[test_case]
fn a_oneshot_longer_than_the_clamp_fires_at_the_clamp() {
    let clamp = Duration::from_millis(5);
    for deadline in [true, false] {
        let ran = in_timer_mode(deadline, || {
            let usual = with_lapic(|lapic| lapic.set_max_oneshot(clamp));
            assert_eq!(usual, crate::cpu::lapic::MAX_ONESHOT);
            let (count, _) = test_timer_fired();
            let start = without_interrupts(|| {
                let start = now();
                with_lapic(|lapic| lapic.arm_oneshot(TEST_TIMER_VECTOR, Duration::from_secs(3600)));
                start
            });
            let fired = wait_for(Duration::from_secs(1), || test_timer_fired().0 > count);
            with_lapic(|lapic| lapic.set_max_oneshot(usual));
            assert!(fired, "a one-shot clamped to {clamp:?} never fired (TSC-deadline mode: {deadline})");
            let (after, fired_at) = test_timer_fired();
            assert_eq!(after, count + 1, "one arming fired more than once");
            // Count mode can be early by the calibration error (as in `check_oneshot`).
            let min = if deadline { clamp } else { clamp * 98 / 100 } - Duration::from_micros(1);
            assert!(fired_at - start >= min, "fired after {:?}, before the {clamp:?} clamp", fired_at - start);
            // A delay under the clamp is left as it is (the usual clamp is back).
            let (count, _) = test_timer_fired();
            with_lapic(|lapic| lapic.arm_oneshot(TEST_TIMER_VECTOR, Duration::from_secs(3600)));
            busy_wait(Duration::from_millis(20));
            let (after, _) = test_timer_fired();
            with_lapic(|lapic| lapic.disarm());
            assert_eq!(after, count, "an hour's one-shot fired within 20 ms with the usual clamp");
        });
        if ran.is_none() {
            s_print!("(TSC-deadline mode skipped) ");
        }
    }
}

/// The production timer vector has a handler that counts on this core and EOIs (a second arming also arrives).
#[test_case]
fn timer_vector_handler_counts_per_core() {
    // SAFETY: tests run on the BSP after `per_cpu_init`.
    let counter = &unsafe { get_cpu_info() }.timer_interrupts;
    for _ in 0..2 {
        let before = counter.load(Ordering::Relaxed);
        with_lapic(|lapic| lapic.arm_oneshot(TIMER_VECTOR, Duration::from_millis(1)));
        assert!(
            wait_for(Duration::from_secs(1), || counter.load(Ordering::Relaxed) == before + 1),
            "TIMER_VECTOR did not fire"
        );
    }
}
