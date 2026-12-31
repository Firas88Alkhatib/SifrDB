//! Clock arithmetic for the SifrDB kernel (roadmap 1.1), kept free of hardware access so it is tested on the host.
//!
//! - [`Scale`]: converts counts of one clock into another (TSC ticks → nanoseconds, nanoseconds → TSC ticks or LAPIC
//!   timer counts) with one 64×64→128 multiply and one shift. The division happens once, in [`Scale::new`].
//! - [`Instant`]: nanoseconds since boot, with `core::time::Duration` arithmetic.
//! - [`pm_timer_delta`]: elapsed ticks of the 24- or 32-bit ACPI PM timer across a wrap.
//! - [`median`], [`hz_from_ratio`], [`relative_diff_ppm`], [`cpuid15_tsc_hz`]: calibration helpers.
//! - The wall clock (roadmap 8.2b, ADR 0013): [`pvclock`] (KVM's paravirtual clock structures and their arithmetic),
//!   [`rtc`] (CMOS RTC register decoding), [`civil`] (dates and Unix seconds) and [`wall`] (which source to believe,
//!   the base of the wall clock and its milliseconds).

#![cfg_attr(not(test), no_std)]

pub mod civil;
pub mod pvclock;
pub mod rtc;
pub mod wall;

use core::{
    ops::{Add, AddAssign, Sub},
    time::Duration,
};

pub const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Frequency of the ACPI power-management timer (ACPI spec, "Power Management Timer"): 3.579545 MHz.
pub const PM_TIMER_HZ: u64 = 3_579_545;

/// `x ↦ x · to_hz / from_hz` as `(x · mult) >> shift`, computed in 128 bits so no `u64` input overflows.
///
/// `mult` is normalized into `[2^63, 2^64)` (`shift` in `0..=127`), so it carries 64 significant bits of the ratio;
/// truncating it loses less than one unit, a relative error below `2^-63`. `apply` therefore returns the exact
/// quotient rounded down, minus at most `1 + exact · 2^-63`: at most one less for any result below `2^63` (292 years
/// in nanoseconds), at most two less up to `u64::MAX`. It is monotonic in `x`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale {
    mult: u64,
    shift: u32,
}

impl Scale {
    /// `None` if either frequency is zero.
    pub const fn new(from_hz: u64, to_hz: u64) -> Option<Scale> {
        if from_hz == 0 || to_hz == 0 {
            return None;
        }
        let from = from_hz as u128;
        // `to_hz << 64` fits in a u128 for any u64 `to_hz`.
        let num = (to_hz as u128) << 64;
        let mut mult = num / from;
        let mut shift = 64;
        if mult > u64::MAX as u128 {
            // Ratio ≥ 1: drop low bits. floor(floor(a) / 2) = floor(a / 2), so each halving stays exact.
            while mult > u64::MAX as u128 {
                mult >>= 1;
                shift -= 1;
            }
        } else {
            // Ratio < 1: append `extra` more quotient bits by long division of the remainder, until bit 63 is set.
            // floor(num · 2^k / from) = q · 2^k + floor(r · 2^k / from), and r < from < 2^64 so `r << k` fits for
            // k ≤ 63 (63 is only reached for ratios below 2^-64, where `mult` stays small).
            let extra = {
                let k = mult.leading_zeros() - 64;
                if k > 63 { 63 } else { k }
            };
            let rem = num % from;
            mult = (mult << extra) | ((rem << extra) / from);
            shift += extra;
        }
        Some(Scale { mult: mult as u64, shift })
    }

    /// Rebuilds a scale from [`Scale::mult`] and [`Scale::shift`] (e.g. after storing both in atomics).
    pub const fn from_parts(mult: u64, shift: u32) -> Scale {
        Scale { mult, shift }
    }

    pub const fn mult(self) -> u64 {
        self.mult
    }

    pub const fn shift(self) -> u32 {
        self.shift
    }

    /// `x · to_hz / from_hz`, rounded down, saturating at `u64::MAX`. No division.
    #[inline(always)]
    pub const fn apply(self, x: u64) -> u64 {
        let wide = (x as u128 * self.mult as u128) >> self.shift;
        if wide > u64::MAX as u128 { u64::MAX } else { wide as u64 }
    }
}

/// A point in time, in nanoseconds since boot. Only meaningful on the machine that produced it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Instant(u64);

impl Instant {
    pub const ZERO: Instant = Instant(0);

    pub const fn from_nanos(nanos: u64) -> Instant {
        Instant(nanos)
    }

    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Time from `earlier` to `self`; zero if `earlier` is later.
    pub const fn saturating_duration_since(self, earlier: Instant) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Time from `earlier` to `self`; `None` if `earlier` is later.
    pub const fn checked_duration_since(self, earlier: Instant) -> Option<Duration> {
        match self.0.checked_sub(earlier.0) {
            Some(n) => Some(Duration::from_nanos(n)),
            None => None,
        }
    }

    /// `None` if the result is past `u64::MAX` ns (or `d` alone is).
    pub const fn checked_add(self, d: Duration) -> Option<Instant> {
        let n = d.as_nanos();
        if n > u64::MAX as u128 {
            return None;
        }
        match self.0.checked_add(n as u64) {
            Some(n) => Some(Instant(n)),
            None => None,
        }
    }

    /// `None` if the result would be before boot.
    pub const fn checked_sub(self, d: Duration) -> Option<Instant> {
        let n = d.as_nanos();
        if n > u64::MAX as u128 {
            return None;
        }
        match self.0.checked_sub(n as u64) {
            Some(n) => Some(Instant(n)),
            None => None,
        }
    }
}

/// Panics on overflow, like `std::time::Instant`.
impl Add<Duration> for Instant {
    type Output = Instant;
    fn add(self, d: Duration) -> Instant {
        self.checked_add(d).expect("overflow when adding a duration to an instant")
    }
}

impl AddAssign<Duration> for Instant {
    fn add_assign(&mut self, d: Duration) {
        *self = *self + d;
    }
}

/// Panics on underflow, like `std::time::Instant`.
impl Sub<Duration> for Instant {
    type Output = Instant;
    fn sub(self, d: Duration) -> Instant {
        self.checked_sub(d).expect("overflow when subtracting a duration from an instant")
    }
}

/// Saturates at zero, like `std::time::Instant` (since Rust 1.60).
impl Sub<Instant> for Instant {
    type Output = Duration;
    fn sub(self, earlier: Instant) -> Duration {
        self.saturating_duration_since(earlier)
    }
}

/// `d` in nanoseconds, saturating at `u64::MAX` (about 584 years).
pub const fn duration_as_nanos_saturating(d: Duration) -> u64 {
    let n = d.as_nanos();
    if n > u64::MAX as u128 { u64::MAX } else { n as u64 }
}

/// Ticks from `earlier` to `later` on a free-running up-counter `bits` wide (24 or 32 for the ACPI PM timer: FADT
/// flag `TMR_VAL_EXT`). Correct across one wrap; bits above `bits` in either reading are ignored.
pub const fn pm_timer_delta(earlier: u32, later: u32, bits: u32) -> u32 {
    let mask = if bits >= 32 { u32::MAX } else { (1u32 << bits) - 1 };
    later.wrapping_sub(earlier) & mask
}

/// Median of `values` (sorted in place). For an even count, the lower of the two middle values. `None` if empty.
pub fn median(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[(values.len() - 1) / 2])
}

/// The frequency of a clock that advanced `ticks` while a reference clock of `ref_hz` advanced `ref_ticks`:
/// `ticks · ref_hz / ref_ticks`. `None` if `ref_ticks` is zero or the result does not fit in a `u64`.
pub const fn hz_from_ratio(ticks: u64, ref_ticks: u64, ref_hz: u64) -> Option<u64> {
    if ref_ticks == 0 {
        return None;
    }
    let hz = ticks as u128 * ref_hz as u128 / ref_ticks as u128;
    if hz > u64::MAX as u128 { None } else { Some(hz as u64) }
}

/// `|a − b| / max(a, b)` in parts per million (0 if both are zero).
pub const fn relative_diff_ppm(a: u64, b: u64) -> u64 {
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    if hi == 0 {
        return 0;
    }
    ((hi - lo) as u128 * 1_000_000 / hi as u128) as u64
}

/// TSC frequency from CPUID leaf 0x15 (Intel SDM Vol. 2A, CPUID, "Time Stamp Counter and Nominal Core Crystal Clock
/// Information Leaf"): `ECX · EBX / EAX` Hz, where EAX/EBX is the TSC/crystal ratio and ECX the crystal frequency.
/// `None` unless all three are nonzero (a zero ECX means the crystal frequency is not enumerated).
pub const fn cpuid15_tsc_hz(eax: u32, ebx: u32, ecx: u32) -> Option<u64> {
    if eax == 0 || ebx == 0 || ecx == 0 {
        return None;
    }
    Some(ecx as u64 * ebx as u64 / eax as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact `x · to / from`, rounded down, computed with a division.
    fn exact(x: u64, from: u64, to: u64) -> u128 {
        x as u128 * to as u128 / from as u128
    }

    const FREQS: [u64; 8] =
        [100_000_000, 1_000_000_000, 1_995_959_000, 2_000_000_000, 3_579_545, 62_500_000, 3_700_123_456, 9_999_999_999];

    #[test]
    fn scale_rejects_zero() {
        assert_eq!(Scale::new(0, 1), None);
        assert_eq!(Scale::new(1, 0), None);
    }

    #[test]
    fn scale_is_exact_for_simple_ratios() {
        let half = Scale::new(2_000_000_000, NANOS_PER_SEC).unwrap();
        assert_eq!(half.apply(2_000_000_000), NANOS_PER_SEC);
        assert_eq!(half.apply(3), 1);
        let ten = Scale::new(100_000_000, NANOS_PER_SEC).unwrap();
        assert_eq!(ten.apply(7), 70);
        let one = Scale::new(NANOS_PER_SEC, NANOS_PER_SEC).unwrap();
        assert_eq!(one.apply(u64::MAX), u64::MAX);
        assert_eq!(one.apply(12345), 12345);
        // Extreme ratios still normalize and stay within one unit.
        let tiny = Scale::new(u64::MAX, 1).unwrap();
        assert!(tiny.apply(u64::MAX) <= 1 && tiny.apply(u64::MAX - 1) == 0);
        assert_eq!(Scale::new(1, u64::MAX).unwrap().apply(1), u64::MAX);
    }

    #[test]
    fn scale_keeps_most_precision() {
        for from in FREQS {
            for to in [NANOS_PER_SEC, from / 16 + 1, PM_TIMER_HZ] {
                let s = Scale::new(from, to).unwrap();
                assert!(s.mult() > u64::MAX / 2, "{from}->{to}: {s:?} wastes bits");
            }
        }
    }

    #[test]
    fn scale_matches_division_within_one_unit_across_the_range() {
        let xs = [0, 1, 2, 999, 1 << 20, 1_995_959_000, 1 << 40, 123_456_789_012_345, 1 << 62, u64::MAX / 3, u64::MAX];
        for from in FREQS {
            for to in [NANOS_PER_SEC, from / 16 + 1, PM_TIMER_HZ] {
                let s = Scale::new(from, to).unwrap();
                for x in xs {
                    let want = exact(x, from, to);
                    let got = s.apply(x);
                    if want > u64::MAX as u128 {
                        assert_eq!(got, u64::MAX, "{x} * {to} / {from} must saturate");
                    } else {
                        // At most one below under 2^63, at most two below up to u64::MAX (see `Scale`).
                        let want = want as u64;
                        let slack = if want < 1 << 63 { 1 } else { 2 };
                        assert!(got <= want && want - got <= slack, "{x} * {to} / {from}: got {got}, want {want}");
                    }
                }
            }
        }
    }

    #[test]
    fn large_tsc_values_do_not_overflow() {
        // 2^63 ticks at 2 GHz (about 146 years) still converts exactly.
        let s = Scale::new(2_000_000_000, NANOS_PER_SEC).unwrap();
        assert_eq!(s.apply(1 << 63), 1 << 62);
        assert_eq!(s.apply(u64::MAX), u64::MAX / 2);
        // At 100 MHz, u64::MAX ticks is more than u64::MAX ns: saturates instead of wrapping.
        assert_eq!(Scale::new(100_000_000, NANOS_PER_SEC).unwrap().apply(u64::MAX), u64::MAX);
        // And the inverse direction (ns → ticks at 10 GHz) saturates too.
        assert_eq!(Scale::new(NANOS_PER_SEC, 10_000_000_000).unwrap().apply(u64::MAX), u64::MAX);
    }

    #[test]
    fn scale_is_monotonic() {
        let s = Scale::new(1_995_959_000, NANOS_PER_SEC).unwrap();
        let mut prev = 0;
        let mut x: u64 = 0;
        for step in 0..200_000u64 {
            x = x.wrapping_add(step % 7 + 1);
            let y = s.apply(x);
            assert!(y >= prev);
            prev = y;
        }
        let mut prev = 0;
        for x in (0..64).map(|b| 1u64 << b).chain([u64::MAX]) {
            let y = s.apply(x);
            assert!(y >= prev);
            prev = y;
        }
    }

    #[test]
    fn round_trip_ns_ticks_ns_loses_at_most_a_tick() {
        for hz in FREQS {
            let to_ns = Scale::new(hz, NANOS_PER_SEC).unwrap();
            let to_ticks = Scale::new(NANOS_PER_SEC, hz).unwrap();
            for ns in [1_000, 10_000_000, 5_000_000, NANOS_PER_SEC, 86_400 * NANOS_PER_SEC] {
                let back = to_ns.apply(to_ticks.apply(ns));
                let one_tick_ns = NANOS_PER_SEC / hz + 2;
                assert!(back <= ns && ns - back <= one_tick_ns, "{hz} Hz: {ns} -> {back}");
            }
        }
    }

    #[test]
    fn from_parts_round_trips() {
        let s = Scale::new(1_995_959_000, NANOS_PER_SEC).unwrap();
        assert_eq!(Scale::from_parts(s.mult(), s.shift()), s);
    }

    #[test]
    fn instant_arithmetic() {
        let a = Instant::from_nanos(1_000);
        let b = a + Duration::from_micros(5);
        assert_eq!(b.as_nanos(), 6_000);
        assert_eq!(b - a, Duration::from_nanos(5_000));
        assert_eq!(a - b, Duration::ZERO, "earlier - later saturates");
        assert_eq!(b.checked_duration_since(a), Some(Duration::from_nanos(5_000)));
        assert_eq!(a.checked_duration_since(b), None);
        assert_eq!(b - Duration::from_nanos(6_000), Instant::ZERO);
        assert_eq!(a.checked_sub(Duration::from_nanos(1_001)), None);
        assert_eq!(Instant::from_nanos(u64::MAX).checked_add(Duration::from_nanos(1)), None);
        assert_eq!(Instant::ZERO.checked_add(Duration::MAX), None, "a duration beyond u64 ns does not wrap");
        let mut c = a;
        c += Duration::from_nanos(1);
        assert_eq!(c.as_nanos(), 1_001);
        assert!(a < b && c > a);
    }

    #[test]
    #[should_panic(expected = "overflow")]
    fn instant_add_overflow_panics() {
        let _ = Instant::from_nanos(u64::MAX) + Duration::from_nanos(1);
    }

    #[test]
    fn duration_nanos_saturate() {
        assert_eq!(duration_as_nanos_saturating(Duration::from_millis(10)), 10_000_000);
        assert_eq!(duration_as_nanos_saturating(Duration::MAX), u64::MAX);
    }

    #[test]
    fn pm_timer_wraps_at_24_bits() {
        assert_eq!(pm_timer_delta(0x10, 0x30, 24), 0x20);
        assert_eq!(pm_timer_delta(0xFF_FFF0, 0x10, 24), 0x20);
        assert_eq!(pm_timer_delta(0xFF_FFFF, 0, 24), 1);
        // Bits 24..32 are reserved (read as zero) on a 24-bit timer; garbage there is ignored.
        assert_eq!(pm_timer_delta(0xAB00_0010, 0x0000_0030, 24), 0x20);
        assert_eq!(pm_timer_delta(5, 5, 24), 0);
    }

    #[test]
    fn pm_timer_wraps_at_32_bits() {
        assert_eq!(pm_timer_delta(0xFFFF_FFF0, 0x10, 32), 0x20);
        assert_eq!(pm_timer_delta(0x00FF_FFF0, 0x0100_0010, 32), 0x20, "no wrap at 2^24 on a 32-bit timer");
        assert_eq!(pm_timer_delta(0, u32::MAX, 32), u32::MAX);
    }

    #[test]
    fn median_picks_the_middle() {
        assert_eq!(median(&mut []), None);
        assert_eq!(median(&mut [7]), Some(7));
        assert_eq!(median(&mut [5, 1, 9, 3, 7]), Some(5));
        assert_eq!(median(&mut [10, 1_000_000, 11, 12, 9]), Some(11), "an outlier does not move it");
        assert_eq!(median(&mut [4, 1, 3, 2]), Some(2), "even count: lower middle");
    }

    #[test]
    fn hz_from_ratio_works() {
        // One second of PM timer against 1.995959 G TSC ticks, and a plain 1:2 ratio.
        assert_eq!(hz_from_ratio(1_995_959_000, PM_TIMER_HZ, PM_TIMER_HZ), Some(1_995_959_000));
        assert_eq!(hz_from_ratio(500, 1_000, 3_000), Some(1_500));
        assert_eq!(hz_from_ratio(1, 0, 1), None);
        assert_eq!(hz_from_ratio(u64::MAX, 1, 2), None);
        // Large values do not overflow the intermediate product.
        assert_eq!(hz_from_ratio(u64::MAX, u64::MAX, NANOS_PER_SEC), Some(NANOS_PER_SEC));
    }

    #[test]
    fn relative_diff_in_ppm() {
        assert_eq!(relative_diff_ppm(100, 99), 10_000);
        assert_eq!(relative_diff_ppm(99, 100), 10_000);
        assert_eq!(relative_diff_ppm(0, 0), 0);
        assert_eq!(relative_diff_ppm(u64::MAX, 0), 1_000_000);
    }

    #[test]
    fn cpuid15_needs_all_three_fields() {
        // An Intel part with a 24 MHz crystal and a 2.4 GHz TSC: ratio 200/2.
        assert_eq!(cpuid15_tsc_hz(2, 200, 24_000_000), Some(2_400_000_000));
        assert_eq!(cpuid15_tsc_hz(0, 200, 24_000_000), None);
        assert_eq!(cpuid15_tsc_hz(2, 0, 24_000_000), None);
        assert_eq!(cpuid15_tsc_hz(2, 200, 0), None);
    }
}
