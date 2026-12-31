//! The wall clock's start value (roadmap 8.2b, ADR 0013 "Clock"): which of the two boot-time sources to believe.
//!
//! Wall time = a base + the monotonic clock, where the base is the Unix time at which the monotonic clock read 0.
//! Each source gives a base: KVM's paravirtual clock ([`pvclock`](crate::pvclock), nanosecond resolution) and the CMOS
//! RTC ([`rtc`](crate::rtc), whole seconds, so its base is late by up to its resolution and the read). Bases of
//! the two sources are comparable whenever they were read.

use crate::NANOS_PER_SEC;

/// 2020-01-01 00:00:00 UTC: a base before it is wrong (an RTC that lost its battery reads 1970 or 2000).
pub const PLAUSIBLE_FROM_NS: u64 = 1_577_836_800 * NANOS_PER_SEC;
/// 2200-01-01 00:00:00 UTC: a base from here on is wrong (kvmclock values centuries ahead were reported for KVM
/// nested under Hyper-V: lkml 2604.0/07400).
pub const PLAUSIBLE_UNTIL_NS: u64 = 7_258_118_400 * NANOS_PER_SEC;
/// Two plausible sources further apart than this get a warning (an RTC kept in local time is the likely cause).
pub const DISAGREEMENT_NS: u64 = 120 * NANOS_PER_SEC;

/// Whether `unix_ns` can be the time of a boot: within 2020-01-01 .. 2200-01-01 (the end excluded).
pub const fn plausible(unix_ns: u64) -> bool {
    unix_ns >= PLAUSIBLE_FROM_NS && unix_ns < PLAUSIBLE_UNTIL_NS
}

/// A source of the wall clock at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `MSR_KVM_WALL_CLOCK_NEW` with the kvmclock system time.
    Kvm,
    /// The CMOS real-time clock.
    Rtc,
}

impl Source {
    /// The name in the boot log line (`cargo xtask e2e` parses it).
    pub const fn name(self) -> &'static str {
        match self {
            Source::Kvm => "KVM",
            Source::Rtc => "RTC",
        }
    }
}

/// What [`choose`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    /// The base: Unix nanoseconds at which the monotonic clock read 0.
    pub base_ns: u64,
    pub source: Source,
    /// Both sources are plausible but more than [`DISAGREEMENT_NS`] apart: worth a warning that names both.
    pub disagree: bool,
}

/// The base to use, from what each source gave (`None`: the source is absent or its read failed): KVM's when it is
/// plausible, else the RTC's when that is plausible, else `None` (the caller fails the boot: a database with expiries
/// must not run on a made-up time). A plausible KVM value is kept even when a plausible RTC disagrees.
pub const fn choose(kvm: Option<u64>, rtc: Option<u64>) -> Option<Choice> {
    let kvm = match kvm {
        Some(ns) if plausible(ns) => Some(ns),
        _ => None,
    };
    let rtc = match rtc {
        Some(ns) if plausible(ns) => Some(ns),
        _ => None,
    };
    match (kvm, rtc) {
        (Some(k), Some(r)) => {
            Some(Choice { base_ns: k, source: Source::Kvm, disagree: k.abs_diff(r) > DISAGREEMENT_NS })
        }
        (Some(k), None) => Some(Choice { base_ns: k, source: Source::Kvm, disagree: false }),
        (None, Some(r)) => Some(Choice { base_ns: r, source: Source::Rtc, disagree: false }),
        (None, None) => None,
    }
}

/// The base of a source that read whole Unix seconds `unix_secs` when the monotonic clock read `mono_ns`. `None` if
/// it does not fit (also a monotonic clock that started before 1970).
pub const fn base_from_secs(unix_secs: u64, mono_ns: u64) -> Option<u64> {
    match unix_secs.checked_mul(NANOS_PER_SEC) {
        Some(ns) => ns.checked_sub(mono_ns),
        None => None,
    }
}

/// Unix milliseconds at the monotonic time `mono_ns` for the base `base_ns`: one sum in nanoseconds (saturating, so
/// it cannot wrap back), converted once. Monotonic in `mono_ns`.
#[inline(always)]
pub const fn unix_ms(base_ns: u64, mono_ns: u64) -> u64 {
    base_ns.saturating_add(mono_ns) / 1_000_000
}

/// The inverse of [`unix_ms`]: the first monotonic time (ns) at which the clock of base `base_ns` reads `unix_ms` or
/// later; 0 when it did so from the start. `None`: it never does (`unix_ms` is past what [`unix_ms`] can return, the
/// year 2554: its nanoseconds do not fit). For a timer that waits for a wall-clock time (an expiry).
#[inline]
pub const fn mono_of_unix_ms(base_ns: u64, unix_ms: u64) -> Option<u64> {
    match unix_ms.checked_mul(1_000_000) {
        Some(ns) => Some(ns.saturating_sub(base_ns)),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::civil::DateTime;

    const SEC: u64 = NANOS_PER_SEC;
    /// 2026-12-30 14:03:07.25.
    const NOW: u64 = 1_798_639_387 * SEC + 250_000_000;

    #[test]
    fn the_window_is_2020_to_2200() {
        let start = DateTime { year: 2020, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
        let end = DateTime { year: 2200, ..start };
        assert_eq!(PLAUSIBLE_FROM_NS, start.unix_secs().unwrap() * SEC);
        assert_eq!(PLAUSIBLE_UNTIL_NS, end.unix_secs().unwrap() * SEC);
        assert!(plausible(PLAUSIBLE_FROM_NS));
        assert!(!plausible(PLAUSIBLE_FROM_NS - 1));
        assert!(plausible(PLAUSIBLE_UNTIL_NS - 1));
        assert!(!plausible(PLAUSIBLE_UNTIL_NS));
        assert!(plausible(NOW));
        assert!(!plausible(0));
        assert!(!plausible(u64::MAX));
        // A battery-less RTC (2000-01-01) and a kvmclock centuries ahead.
        assert!(!plausible(946_684_800 * SEC));
        assert!(!plausible(NOW + 300 * 365 * 86_400 * SEC));
    }

    #[test]
    fn kvm_is_used_when_it_is_plausible() {
        let kvm = Choice { base_ns: NOW, source: Source::Kvm, disagree: false };
        assert_eq!(choose(Some(NOW), None), Some(kvm), "no RTC");
        assert_eq!(choose(Some(NOW), Some(NOW)), Some(kvm));
        // The RTC is late by up to its resolution: no disagreement.
        assert_eq!(choose(Some(NOW), Some(NOW - 2 * SEC)), Some(kvm));
        // Exactly the limit on either side is still agreement.
        assert_eq!(choose(Some(NOW), Some(NOW - DISAGREEMENT_NS)), Some(kvm));
        assert_eq!(choose(Some(NOW), Some(NOW + DISAGREEMENT_NS)), Some(kvm));
    }

    #[test]
    fn a_plausible_rtc_that_disagrees_gets_a_warning_and_kvm_is_kept() {
        let warned = Choice { base_ns: NOW, source: Source::Kvm, disagree: true };
        assert_eq!(choose(Some(NOW), Some(NOW - DISAGREEMENT_NS - 1)), Some(warned));
        assert_eq!(choose(Some(NOW), Some(NOW + DISAGREEMENT_NS + 1)), Some(warned));
        // An RTC in local time, three hours ahead.
        assert_eq!(choose(Some(NOW), Some(NOW + 3 * 3600 * SEC)), Some(warned));
    }

    #[test]
    fn an_implausible_rtc_does_not_count_against_kvm() {
        let kvm = Choice { base_ns: NOW, source: Source::Kvm, disagree: false };
        for rtc in [0, 946_684_800 * SEC, PLAUSIBLE_FROM_NS - 1, PLAUSIBLE_UNTIL_NS, u64::MAX] {
            assert_eq!(choose(Some(NOW), Some(rtc)), Some(kvm), "RTC {rtc}");
        }
    }

    #[test]
    fn the_rtc_is_used_when_kvm_is_absent_or_implausible() {
        let rtc = Choice { base_ns: NOW - SEC, source: Source::Rtc, disagree: false };
        assert_eq!(choose(None, Some(NOW - SEC)), Some(rtc));
        // The reported bug: a kvmclock centuries ahead. No warning flag: the values are not both plausible (the caller
        // logs an implausible reading itself).
        for kvm in [NOW + 300 * 365 * 86_400 * SEC, PLAUSIBLE_UNTIL_NS, PLAUSIBLE_FROM_NS - 1, 0, u64::MAX] {
            assert_eq!(choose(Some(kvm), Some(NOW - SEC)), Some(rtc), "KVM {kvm}");
        }
    }

    #[test]
    fn no_usable_source_is_none() {
        assert_eq!(choose(None, None), None);
        for bad in [0, PLAUSIBLE_FROM_NS - 1, PLAUSIBLE_UNTIL_NS, u64::MAX] {
            assert_eq!(choose(Some(bad), None), None);
            assert_eq!(choose(None, Some(bad)), None);
            assert_eq!(choose(Some(bad), Some(bad)), None);
            assert_eq!(choose(Some(bad), Some(u64::MAX - bad)), None);
        }
    }

    /// The rule as the design states it, over every pair of source values from a grid that has each class (absent,
    /// below, at and inside the window's two ends, around the 2-minute limit from `NOW`, far ahead).
    #[test]
    fn every_combination_of_the_two_sources() {
        let grid = [
            None,
            Some(0),
            Some(946_684_800 * SEC),
            Some(PLAUSIBLE_FROM_NS - 1),
            Some(PLAUSIBLE_FROM_NS),
            Some(PLAUSIBLE_FROM_NS + DISAGREEMENT_NS),
            Some(PLAUSIBLE_FROM_NS + DISAGREEMENT_NS + 1),
            Some(NOW - 3 * 3600 * SEC),
            Some(NOW - DISAGREEMENT_NS - 1),
            Some(NOW - DISAGREEMENT_NS),
            Some(NOW - SEC),
            Some(NOW),
            Some(NOW + DISAGREEMENT_NS),
            Some(NOW + DISAGREEMENT_NS + 1),
            Some(PLAUSIBLE_UNTIL_NS - DISAGREEMENT_NS - 2),
            Some(PLAUSIBLE_UNTIL_NS - 1),
            Some(PLAUSIBLE_UNTIL_NS),
            Some(NOW + 300 * 365 * 86_400 * SEC),
            Some(u64::MAX),
        ];
        let in_window = |v: Option<u64>| v.filter(|ns| (PLAUSIBLE_FROM_NS..PLAUSIBLE_UNTIL_NS).contains(ns));
        let (mut kvm_used, mut rtc_used, mut warned, mut failed) = (0, 0, 0, 0);
        for kvm in grid {
            for rtc in grid {
                let got = choose(kvm, rtc);
                let want = match (in_window(kvm), in_window(rtc)) {
                    (Some(k), Some(r)) => {
                        let apart = k.max(r) - k.min(r);
                        Some(Choice { base_ns: k, source: Source::Kvm, disagree: apart > 120 * SEC })
                    }
                    (Some(k), None) => Some(Choice { base_ns: k, source: Source::Kvm, disagree: false }),
                    (None, Some(r)) => Some(Choice { base_ns: r, source: Source::Rtc, disagree: false }),
                    (None, None) => None,
                };
                assert_eq!(got, want, "KVM {kvm:?}, RTC {rtc:?}");
                match got {
                    None => failed += 1,
                    Some(c) => {
                        // Never a made-up time: the base is one of the readings, and a plausible one.
                        assert!(plausible(c.base_ns));
                        assert_eq!(Some(c.base_ns), if c.source == Source::Kvm { kvm } else { rtc });
                        kvm_used += usize::from(c.source == Source::Kvm);
                        rtc_used += usize::from(c.source == Source::Rtc);
                        warned += usize::from(c.disagree);
                    }
                }
            }
        }
        // 12 of the 19 values are plausible.
        assert_eq!((kvm_used, rtc_used, failed), (12 * 19, 7 * 12, 7 * 7));
        assert!(warned > 50 && warned < 12 * 12 - 12, "{warned} pairs disagree");
    }

    /// The one case the design names: KVM plausible, the RTC implausible and far from it. KVM's is used and nothing
    /// warns (a dead RTC battery is not a disagreement); and the reverse, where the RTC must win without a warning.
    #[test]
    fn an_implausible_source_far_from_a_plausible_one_never_warns() {
        let year_2000 = 946_684_800 * SEC;
        assert!(NOW - year_2000 > DISAGREEMENT_NS);
        assert_eq!(
            choose(Some(NOW), Some(year_2000)),
            Some(Choice { base_ns: NOW, source: Source::Kvm, disagree: false })
        );
        let centuries_ahead = NOW + 300 * 365 * 86_400 * SEC;
        assert_eq!(
            choose(Some(centuries_ahead), Some(NOW)),
            Some(Choice { base_ns: NOW, source: Source::Rtc, disagree: false })
        );
        // Both plausible, a year apart: KVM's with the warning, whichever is ahead.
        let year = 365 * 86_400 * SEC;
        assert_eq!(
            choose(Some(NOW), Some(NOW + year)),
            Some(Choice { base_ns: NOW, source: Source::Kvm, disagree: true })
        );
        assert_eq!(
            choose(Some(NOW + year), Some(NOW)),
            Some(Choice { base_ns: NOW + year, source: Source::Kvm, disagree: true })
        );
    }

    /// `unix_ms` against 128-bit arithmetic, and monotonic in both arguments, over random values of every size.
    #[test]
    fn unix_ms_matches_wide_arithmetic() {
        let mut state = 0x00C1_0C4Bu64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            // Every size, and one in eight near the top so that sums saturate.
            if v % 8 == 0 { u64::MAX - (v >> 44) } else { v >> (v % 61) }
        };
        let mut saturated = 0;
        for _ in 0..100_000 {
            let (base, mono, step) = (next(), next(), next() % 3_000_000);
            let wide = base as u128 + mono as u128;
            let want = (wide.min(u64::MAX as u128) / 1_000_000) as u64;
            assert_eq!(unix_ms(base, mono), want, "{base} + {mono}");
            saturated += usize::from(wide > u64::MAX as u128);
            assert!(unix_ms(base, mono.saturating_add(step)) >= want);
            assert!(unix_ms(base.saturating_add(step), mono) >= want);
        }
        assert!(saturated > 100, "{saturated} sums saturated");
        // A whole millisecond of monotonic time is exactly one more, whatever the base's fraction.
        for base in [NOW, NOW + 1, NOW + 999_999, PLAUSIBLE_FROM_NS, PLAUSIBLE_UNTIL_NS - 1] {
            assert_eq!(unix_ms(base, 1_000_000), unix_ms(base, 0) + 1);
            assert_eq!(unix_ms(base, 3_600 * SEC), unix_ms(base, 0) + 3_600_000);
        }
    }

    /// The RTC's base is whole seconds less the monotonic time: late by the part of the second it does not show, so
    /// it is never ahead of a base taken from the exact time at the same moment.
    #[test]
    fn a_base_from_whole_seconds_is_never_ahead_of_the_exact_one() {
        let mono = 4_250_000_000;
        for fraction in [0, 1, 500_000_000, 999_999_999] {
            let exact = NOW / SEC * SEC + fraction - mono;
            let from_rtc = base_from_secs(NOW / SEC, mono).unwrap();
            assert!(from_rtc <= exact && exact - from_rtc < SEC, "fraction {fraction}");
            assert_eq!(exact - from_rtc, fraction);
        }
    }

    #[test]
    fn source_names() {
        assert_eq!(Source::Kvm.name(), "KVM");
        assert_eq!(Source::Rtc.name(), "RTC");
    }

    #[test]
    fn a_base_from_whole_seconds() {
        assert_eq!(base_from_secs(1_798_639_387, 4_250_000_000), Some(1_798_639_382_750_000_000));
        assert_eq!(base_from_secs(5, 5 * SEC), Some(0));
        assert_eq!(base_from_secs(5, 5 * SEC + 1), None, "a monotonic clock older than the epoch");
        assert_eq!(base_from_secs(u64::MAX / SEC, 0), Some(u64::MAX / SEC * SEC));
        assert_eq!(base_from_secs(u64::MAX / SEC + 1, 0), None, "the seconds do not fit in nanoseconds");
    }

    /// The inverse is exact on both sides of the millisecond: the clock reads the time at the instant returned and
    /// an earlier one a nanosecond before.
    #[test]
    fn the_inverse_of_unix_ms_is_the_first_instant_of_the_millisecond() {
        // `NOW` is 250 ms into its second: 1 ms later begins 1 000 000 ns on.
        let ms = unix_ms(NOW, 0);
        assert_eq!(mono_of_unix_ms(NOW, ms + 1), Some(1_000_000));
        assert_eq!(mono_of_unix_ms(NOW, ms + 3_600_000), Some(3_600 * SEC));
        // A base with a fraction of a millisecond: the next millisecond begins that much sooner.
        assert_eq!(mono_of_unix_ms(NOW + 1, ms + 1), Some(999_999));
        assert_eq!(mono_of_unix_ms(NOW + 999_999, ms + 1), Some(1));
        for base in [0, 1, NOW, NOW + 1, NOW + 999_999, PLAUSIBLE_FROM_NS, PLAUSIBLE_UNTIL_NS - 1] {
            for ahead in [1, 2, 999, 86_400_000, 300 * 365 * 86_400_000] {
                let target = unix_ms(base, 0) + ahead;
                let at = mono_of_unix_ms(base, target).unwrap();
                assert_eq!(unix_ms(base, at), target, "base {base}, {ahead} ms ahead");
                assert_eq!(unix_ms(base, at - 1), target - 1, "base {base}, {ahead} ms ahead: not the first instant");
            }
        }
    }

    /// A time the clock already showed at its start (or before it) is reached at once.
    #[test]
    fn the_inverse_of_a_past_time_is_the_start() {
        let ms = unix_ms(NOW, 0);
        for past in [0, 1, ms - 86_400_000, ms - 1, ms] {
            assert_eq!(mono_of_unix_ms(NOW, past), Some(0), "{past}");
        }
        // A base inside a millisecond: that millisecond is showing at the start.
        assert_eq!(mono_of_unix_ms(NOW + 999_999, ms), Some(0));
        assert_eq!(mono_of_unix_ms(0, 0), Some(0));
    }

    /// A time whose nanoseconds do not fit is never reached (the clock saturates below it); the last one that fits
    /// is, exactly.
    #[test]
    fn the_inverse_of_a_time_the_clock_never_shows_is_none() {
        let last = u64::MAX / 1_000_000;
        assert_eq!(unix_ms(NOW, u64::MAX), last, "the clock's last value");
        let at = mono_of_unix_ms(NOW, last).unwrap();
        assert_eq!(at, last * 1_000_000 - NOW);
        assert_eq!((unix_ms(NOW, at), unix_ms(NOW, at - 1)), (last, last - 1));
        for never in [last + 1, last + 2, u64::MAX / 1000, u64::MAX - 1, u64::MAX] {
            assert_eq!(mono_of_unix_ms(NOW, never), None, "{never}");
            assert_eq!(mono_of_unix_ms(0, never), None, "{never}");
            assert_eq!(mono_of_unix_ms(u64::MAX, never), None, "{never}");
        }
        // A base at the very end shows its last millisecond from the start.
        assert_eq!(mono_of_unix_ms(u64::MAX, last), Some(0));
    }

    /// The inverse against `unix_ms` over random values of every size: `Some(m)` is the first instant at which the
    /// clock reads the time or later, `None` means no instant does.
    #[test]
    fn the_inverse_matches_unix_ms() {
        let mut state = 0x5EED_0825u64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            if v % 8 == 0 { u64::MAX - (v >> 44) } else { v >> (v % 61) }
        };
        let (mut none, mut past, mut ahead) = (0, 0, 0);
        for i in 0..200_000 {
            let base = next();
            // Half of the targets near the clock's own range for this base, so that many lie just ahead of it.
            let target = if i % 2 == 0 { next() } else { unix_ms(base, next() >> 8) };
            match mono_of_unix_ms(base, target) {
                None => {
                    assert!(unix_ms(base, u64::MAX) < target, "base {base}: {target} is reached");
                    none += 1;
                }
                Some(0) => {
                    assert!(unix_ms(base, 0) >= target, "base {base}: {target} is not showing at the start");
                    past += 1;
                }
                Some(m) => {
                    assert!(unix_ms(base, m) >= target, "base {base}: {target} not reached at {m}");
                    assert!(unix_ms(base, m - 1) < target, "base {base}: {target} reached before {m}");
                    ahead += 1;
                }
            }
        }
        assert!(none > 1000 && past > 1000 && ahead > 1000, "{none} never, {past} past, {ahead} ahead");
    }

    #[test]
    fn unix_ms_sums_first_and_converts_once() {
        // 0.6 ms + 0.6 ms is 1 ms: converting each part first would give 0.
        assert_eq!(unix_ms(600_000, 600_000), 1);
        assert_eq!(unix_ms(NOW, 0), 1_798_639_387_250);
        assert_eq!(unix_ms(NOW, 999_999), 1_798_639_387_250);
        assert_eq!(unix_ms(NOW, 1_000_000), 1_798_639_387_251);
        assert_eq!(unix_ms(NOW, 86_400 * SEC), 1_798_639_387_250 + 86_400_000);
        assert_eq!(unix_ms(0, 0), 0);
        // Saturates instead of wrapping to a small time.
        assert_eq!(unix_ms(u64::MAX, 1), u64::MAX / 1_000_000);
        assert_eq!(unix_ms(NOW, u64::MAX), u64::MAX / 1_000_000);
        let mut prev = 0;
        for mono in (0..5_000_000u64).step_by(7_919) {
            let ms = unix_ms(NOW, mono);
            assert!(ms >= prev);
            prev = ms;
        }
    }
}
