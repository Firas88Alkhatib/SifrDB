//! Calendar arithmetic for the wall clock (roadmap 8.2b): days since the Unix epoch from a date of the proleptic
//! Gregorian calendar and back, and a time of day on top. No leap seconds (Unix time has none).
//!
//! The day algorithms are Howard Hinnant's `days_from_civil` and `civil_from_days` ("chrono-Compatible Low-Level Date
//! Algorithms"): eras of 400 years (146097 days) that start on March 1, so the leap day is an era's last day.

pub const SECS_PER_DAY: u64 = 86_400;

/// Whether `year` is a leap year of the Gregorian calendar.
pub const fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days of `month` (1-12) in `year`; 0 for a month outside 1-12.
pub const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days from 1970-01-01 to `year`-`month`-`day` (negative before it). `month` is 1-12 and `day` 1-31; a day past the
/// month's end counts on into the next month (callers that need a real date check [`days_in_month`] first). Meant for
/// years within a few million of 1970 (no overflow check).
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    // Years start in March: January and February belong to the year before.
    let y = if month <= 2 { year - 1 } else { year };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let year_of_era = y - era * 400; // 0..=399
    let month_from_march = (month as i64 + 9) % 12; // March = 0
    let day_of_year = (153 * month_from_march + 2) / 5 + day as i64 - 1; // 0..=365
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year; // 0..=146096
    era * 146_097 + day_of_era - 719_468
}

/// The date (year, month 1-12, day 1-31) that is `days` days after 1970-01-01: the inverse of [`days_from_civil`].
pub const fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let day_of_era = z - era * 146_097; // 0..=146096
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365; // 0..=399
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // 0..=365
    let month_from_march = (5 * day_of_year + 2) / 153; // 0..=11
    let day = (day_of_year - (153 * month_from_march + 2) / 5 + 1) as u32;
    let month = (if month_from_march < 10 { month_from_march + 3 } else { month_from_march - 9 }) as u32;
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// A date and a time of day, UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub year: i64,
    /// 1-12.
    pub month: u32,
    /// 1-31.
    pub day: u32,
    /// 0-23.
    pub hour: u32,
    /// 0-59.
    pub minute: u32,
    /// 0-59.
    pub second: u32,
}

impl DateTime {
    /// The date and time `secs` seconds after 1970-01-01 00:00:00.
    pub const fn from_unix_secs(secs: u64) -> DateTime {
        let (year, month, day) = civil_from_days((secs / SECS_PER_DAY) as i64);
        let of_day = (secs % SECS_PER_DAY) as u32;
        DateTime { year, month, day, hour: of_day / 3600, minute: of_day / 60 % 60, second: of_day % 60 }
    }

    /// Seconds from 1970-01-01 00:00:00 to this date and time. `None` unless every field is in its range (the day
    /// within its month, the year 1970 or later) and the result fits.
    pub const fn unix_secs(self) -> Option<u64> {
        if self.year < 1970
            || self.year > i32::MAX as i64
            || self.month < 1
            || self.month > 12
            || self.day < 1
            || self.day > days_in_month(self.year, self.month)
            || self.hour > 23
            || self.minute > 59
            || self.second > 59
        {
            return None;
        }
        // From 1970 on the day count is not negative, and with a year below 2^31 the seconds fit easily.
        let days = days_from_civil(self.year, self.month, self.day) as u64;
        Some(days * SECS_PER_DAY + self.hour as u64 * 3600 + self.minute as u64 * 60 + self.second as u64)
    }
}

/// `2026-12-30 14:03:07`.
impl core::fmt::Display for DateTime {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2038, 1, 19), 24_855);
        // 2100 is not a leap year: March 1 follows February 28.
        assert_eq!(days_from_civil(2100, 3, 1), days_from_civil(2100, 2, 28) + 1);
        assert_eq!(days_from_civil(2100, 3, 1), 47_541);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
        assert_eq!(civil_from_days(47_540), (2100, 2, 28));
        assert_eq!(civil_from_days(24_855), (2038, 1, 19));
    }

    #[test]
    fn known_times() {
        // The last second a signed 32-bit time_t holds.
        let t = DateTime { year: 2038, month: 1, day: 19, hour: 3, minute: 14, second: 7 };
        assert_eq!(t.unix_secs(), Some(i32::MAX as u64));
        assert_eq!(DateTime::from_unix_secs(i32::MAX as u64), t);
        // `date -u -d @1798639387`.
        let t = DateTime { year: 2026, month: 12, day: 30, hour: 14, minute: 3, second: 7 };
        assert_eq!(t.unix_secs(), Some(1_798_639_387));
        assert_eq!(DateTime::from_unix_secs(1_798_639_387), t);
        assert_eq!(std::format!("{t}"), "2026-12-30 14:03:07");
        assert_eq!(std::format!("{}", DateTime::from_unix_secs(0)), "1970-01-01 00:00:00");
        assert_eq!(std::format!("{}", DateTime::from_unix_secs(951_868_799)), "2000-02-29 23:59:59");
        // The plausibility window's ends (`wall`).
        assert_eq!(DateTime::from_unix_secs(1_577_836_800), DateTime { year: 2020, month: 1, day: 1, ..ZERO });
        assert_eq!(DateTime::from_unix_secs(7_258_118_400), DateTime { year: 2200, month: 1, day: 1, ..ZERO });
    }

    const ZERO: DateTime = DateTime { year: 0, month: 0, day: 0, hour: 0, minute: 0, second: 0 };

    #[test]
    fn leap_years() {
        for (year, leap) in [(1900, false), (1970, false), (1972, true), (2000, true), (2024, true), (2100, false)] {
            assert_eq!(is_leap_year(year), leap, "{year}");
            assert_eq!(days_in_month(year, 2), if leap { 29 } else { 28 });
        }
        assert_eq!(days_in_month(2026, 0), 0);
        assert_eq!(days_in_month(2026, 13), 0);
    }

    /// Both directions against a calendar walked day by day (a model that shares nothing with the era arithmetic),
    /// from 1600-01-01 to the end of 2500: every leap rule and three century years that are not leap.
    #[test]
    fn round_trip_against_a_day_by_day_calendar() {
        let lengths = |year: i64| {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
        };
        // 1600-01-01 is 135140 days before the epoch: 370 years of 365 days and 90 leap days (1600, 1604, .., 1968
        // without 1700, 1800, 1900).
        let mut days = -(370 * 365 + 90);
        let mut count = 0;
        for year in 1600..=2500 {
            for (m, len) in lengths(year).into_iter().enumerate() {
                for day in 1..=len {
                    let month = m as u32 + 1;
                    assert_eq!(days_from_civil(year, month, day), days, "{year}-{month}-{day}");
                    assert_eq!(civil_from_days(days), (year, month, day), "day {days}");
                    days += 1;
                    count += 1;
                }
            }
        }
        assert_eq!(count, 901 * 365 + 219, "the model walked every day");
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }

    /// The era arithmetic at its seams: an era's first day (March 1 of a year divisible by 400) and its last (the
    /// leap day), also before year 0, where the divisions must round down.
    #[test]
    fn era_boundaries() {
        assert_eq!(days_from_civil(0, 3, 1), -719_468);
        assert_eq!(civil_from_days(-719_468), (0, 3, 1));
        assert_eq!(civil_from_days(-719_469), (0, 2, 29), "year 0 is a leap year");
        assert_eq!(days_from_civil(2000, 3, 1) - days_from_civil(1600, 3, 1), 146_097);
        assert_eq!(days_from_civil(2400, 2, 29) + 1, days_from_civil(2400, 3, 1));
        assert_eq!(civil_from_days(days_from_civil(2400, 3, 1) - 1), (2400, 2, 29));
        assert_eq!(days_from_civil(-400, 3, 1), -719_468 - 146_097);
        assert_eq!(civil_from_days(-719_468 - 146_097 - 1), (-400, 2, 29));
        assert_eq!(civil_from_days(-719_468 - 1 - 366), (-1, 2, 28), "year -1 is not a leap year");
        // The years of a century that are and are not leap, by the day after February 28.
        for (year, leap) in [(1900, false), (2000, true), (2100, false), (2200, false), (2300, false), (2400, true)] {
            let next = civil_from_days(days_from_civil(year, 2, 28) + 1);
            assert_eq!(next, if leap { (year, 2, 29) } else { (year, 3, 1) }, "{year}");
        }
    }

    /// Every day of 5600 years around the epoch (14 eras, two of them before year 0): the date of a day is a real
    /// one, converts back to that day, and follows the date of the day before.
    #[test]
    fn every_day_round_trips_and_follows_the_day_before() {
        let (first, last) = (-1_000_000i64, 1_050_000i64);
        let mut prev = civil_from_days(first - 1);
        for days in first..=last {
            let (year, month, day) = civil_from_days(days);
            assert!((1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day), "day {days}");
            assert_eq!(days_from_civil(year, month, day), days, "{year}-{month}-{day}");
            let (py, pm, pd) = prev;
            let want = if pd < days_in_month(py, pm) {
                (py, pm, pd + 1)
            } else if pm < 12 {
                (py, pm + 1, 1)
            } else {
                (py + 1, 1, 1)
            };
            assert_eq!((year, month, day), want, "the day after {py}-{pm}-{pd}");
            prev = (year, month, day);
        }
        assert_eq!(civil_from_days(first).0, -768, "the walk began before year 0");
        assert_eq!(prev.0, 4844);
    }

    /// The seconds of a day at its two ends, and the roll into the next day, month and year.
    #[test]
    fn time_of_day_boundaries() {
        let eve = DateTime { year: 2026, month: 12, day: 31, hour: 23, minute: 59, second: 59 };
        let secs = eve.unix_secs().unwrap();
        assert_eq!(secs, 1_798_761_599);
        assert_eq!(DateTime::from_unix_secs(secs), eve);
        assert_eq!(DateTime::from_unix_secs(secs + 1), DateTime { year: 2027, month: 1, day: 1, ..ZERO });
        assert_eq!(DateTime { year: 2027, month: 1, day: 1, ..ZERO }.unix_secs(), Some(secs + 1));
        // Each field carries into the next at its own limit.
        let t = DateTime::from_unix_secs(secs + 1 + 59);
        assert_eq!((t.hour, t.minute, t.second), (0, 0, 59));
        let t = DateTime::from_unix_secs(secs + 1 + 60);
        assert_eq!((t.hour, t.minute, t.second), (0, 1, 0));
        let t = DateTime::from_unix_secs(secs + 1 + 3_599);
        assert_eq!((t.hour, t.minute, t.second), (0, 59, 59));
        let t = DateTime::from_unix_secs(secs + 1 + 3_600);
        assert_eq!((t.hour, t.minute, t.second), (1, 0, 0));
        let t = DateTime::from_unix_secs(secs + 86_400);
        assert_eq!((t.day, t.hour, t.minute, t.second), (1, 23, 59, 59));
        // The largest year `unix_secs` takes.
        let far = DateTime { year: i32::MAX as i64, month: 12, day: 31, hour: 23, minute: 59, second: 59 };
        let secs = far.unix_secs().unwrap();
        assert_eq!(DateTime::from_unix_secs(secs), far);
        assert_eq!(DateTime { year: i32::MAX as i64 + 1, month: 1, day: 1, ..ZERO }.unix_secs(), None);
        // Display pads every field.
        assert_eq!(
            std::format!("{}", DateTime { year: 2027, month: 1, day: 2, hour: 3, minute: 4, second: 5 }),
            "2027-01-02 03:04:05"
        );
    }

    #[test]
    fn unix_secs_checks_every_field() {
        let good = DateTime { year: 2026, month: 2, day: 28, hour: 23, minute: 59, second: 59 };
        assert!(good.unix_secs().is_some());
        for bad in [
            DateTime { year: 1969, ..good },
            DateTime { year: i64::MAX, ..good },
            DateTime { month: 0, ..good },
            DateTime { month: 13, ..good },
            DateTime { day: 0, ..good },
            DateTime { day: 29, ..good },
            DateTime { hour: 24, ..good },
            DateTime { minute: 60, ..good },
            DateTime { second: 60, ..good },
        ] {
            assert_eq!(bad.unix_secs(), None, "{bad:?}");
        }
        assert!(DateTime { year: 2028, day: 29, ..good }.unix_secs().is_some(), "a leap day");
        assert_eq!(DateTime { year: 1970, month: 1, day: 1, hour: 0, minute: 0, second: 0 }.unix_secs(), Some(0));
    }

    /// Seconds to a date and back, across the whole range the kernel can see and at day boundaries.
    #[test]
    fn seconds_round_trip() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for i in 0..200_000u64 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            // Up to the year 2242 (2^33 seconds), plus every day boundary's neighbours in turn.
            let secs = match i % 4 {
                0 => (state >> 31) % (1 << 33),
                1 => (state >> 40) % 100_000 * SECS_PER_DAY,
                2 => ((state >> 40) % 100_000 * SECS_PER_DAY).saturating_sub(1),
                _ => (state >> 40) % 100_000 * SECS_PER_DAY + 1,
            };
            let t = DateTime::from_unix_secs(secs);
            assert_eq!(t.unix_secs(), Some(secs), "{secs} -> {t:?}");
        }
    }
}
