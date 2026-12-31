//! The CMOS real-time clock (MC146818 and its descendants) as numbers (roadmap 8.2b, ADR 0013): its register indices
//! and the decoding of one consistent set of register values into Unix seconds; the update-in-progress procedure
//! around a port reader the caller passes in ([`attempt`]) and its retry loop as a step machine ([`Reader`]); what the
//! FADT says about the device ([`CmosRtc`]). The kernel does the port I/O, reads the clock and waits
//! (`kernel/src/time/wall.rs`).
//!
//! Source: the MC146818A data sheet (registers, status A and B) and Linux `drivers/rtc/rtc-mc146818-lib.c`
//! (`mc146818_get_time`); the century register's index comes from the FADT (ACPI spec, FADT `CENTURY`).

use crate::civil::DateTime;

/// Register indices (written to port 0x70, the value read from port 0x71).
pub const REG_SECONDS: u8 = 0x00;
pub const REG_MINUTES: u8 = 0x02;
pub const REG_HOURS: u8 = 0x04;
pub const REG_DAY: u8 = 0x07;
pub const REG_MONTH: u8 = 0x08;
pub const REG_YEAR: u8 = 0x09;
pub const REG_STATUS_A: u8 = 0x0A;
pub const REG_STATUS_B: u8 = 0x0B;

/// Status A bit 7, UIP: an update is in progress, the time registers may read anything.
pub const STATUS_A_UIP: u8 = 1 << 7;
/// Status B bit 2, DM: the time registers are binary (clear: BCD).
pub const STATUS_B_BINARY: u8 = 1 << 2;
/// Status B bit 1: the hour is 0-23 (clear: 1-12 with bit 7 of the hour register set for PM).
pub const STATUS_B_24H: u8 = 1 << 1;
/// Bit 7 of the hour register in 12-hour mode: PM.
pub const HOUR_PM: u8 = 1 << 7;

/// The time registers as read, in one consistent set, and status B, which says how to read them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtcRaw {
    pub sec: u8,
    pub min: u8,
    pub hour: u8,
    pub day: u8,
    pub month: u8,
    /// The year within its century, 0-99.
    pub year: u8,
    /// The century register (19, 20, ..; in the same encoding as the others), if the FADT names one. Without it
    /// the year is taken as 20xx.
    pub century: Option<u8>,
    pub status_b: u8,
}

/// A register value as a number: binary as it is, BCD from its two digits (`None` if one is above 9).
const fn field(value: u8, binary: bool) -> Option<u32> {
    if binary {
        return Some(value as u32);
    }
    let (tens, ones) = (value >> 4, value & 0xF);
    if tens > 9 || ones > 9 { None } else { Some(tens as u32 * 10 + ones as u32) }
}

/// The time the registers show, as seconds since the Unix epoch (the RTC is taken to run in UTC).
///
/// `None` rather than a wrong time: a BCD digit above 9, any field outside its range (the day within its month, an
/// hour of 0 or above 12 in 12-hour mode, a year above 99, a century below 19), or a date before 1970. A missing
/// device reads 0xFF everywhere, which fails these checks in either encoding.
pub const fn decode(raw: RtcRaw) -> Option<u64> {
    let binary = raw.status_b & STATUS_B_BINARY != 0;
    let Some(second) = field(raw.sec, binary) else { return None };
    let Some(minute) = field(raw.min, binary) else { return None };
    let Some(day) = field(raw.day, binary) else { return None };
    let Some(month) = field(raw.month, binary) else { return None };
    let Some(year) = field(raw.year, binary) else { return None };
    let hour = if raw.status_b & STATUS_B_24H != 0 {
        let Some(hour) = field(raw.hour, binary) else { return None };
        hour
    } else {
        // 12-hour mode: bit 7 is PM in both encodings and is not part of the number. 12 AM is midnight, 12 PM noon.
        let pm = raw.hour & HOUR_PM != 0;
        let Some(hour) = field(raw.hour & !HOUR_PM, binary) else { return None };
        if hour < 1 || hour > 12 {
            return None;
        }
        hour % 12 + if pm { 12 } else { 0 }
    };
    let century = match raw.century {
        Some(c) => {
            let Some(century) = field(c, binary) else { return None };
            if century < 19 || century > 99 {
                return None;
            }
            century
        }
        None => 20,
    };
    if year > 99 {
        return None;
    }
    // `unix_secs` checks the remaining ranges (month, day within the month, hour, minute, second, 1970 or later).
    DateTime { year: century as i64 * 100 + year as i64, month, day, hour, minute, second }.unix_secs()
}

/// What the FADT says about the CMOS RTC (ACPI spec, FADT): whether it exists and where its century register is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmosRtc {
    /// The RTC is at I/O ports 0x70/0x71. False when `IAPC_BOOT_ARCH` bit 5 ("CMOS RTC Not Present") is set: the
    /// ports must not be used ("IA-PC Boot Architecture Flags").
    pub present: bool,
    /// The CMOS index of the century register (FADT `CENTURY`, offset 108); `None` when the field is 0 (no such
    /// register) or not a CMOS index.
    pub century_index: Option<u8>,
}

impl CmosRtc {
    /// Without a FADT: present, no century register (the PC default).
    pub const DEFAULT: CmosRtc = CmosRtc { present: true, century_index: None };

    /// From the FADT's two fields: `not_present` is `IAPC_BOOT_ARCH` bit 5, `century` the `CENTURY` byte.
    pub const fn from_fadt(not_present: bool, century: u8) -> CmosRtc {
        // Indices 0x00-0x0D are the clock's own registers; bit 7 of the index port is the NMI mask.
        let usable = century >= FIRST_NVRAM_INDEX && century <= MAX_INDEX;
        CmosRtc { present: !not_present, century_index: if usable { Some(century) } else { None } }
    }
}

/// The first CMOS index that is not one of the clock's own registers (0x00-0x0D).
pub const FIRST_NVRAM_INDEX: u8 = 0x0E;
/// The highest CMOS index: bit 7 of the index port is the NMI mask, not part of the index.
pub const MAX_INDEX: u8 = 0x7F;

/// One try at a consistent set of the time registers (Linux's `mc146818_avoid_UIP`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    /// A consistent set of registers.
    Stable(RtcRaw),
    /// An update was in progress: wait a little ([`UPDATE_RECHECK_NS`]).
    Updating,
    /// The second changed under the read: again at once.
    Changed,
}

/// Reads the time registers once through `read` (CMOS register `index` -> its value), between checks that no update
/// ran meanwhile: the second first, then update-in-progress clear and the second unchanged, the registers, and both
/// checks again (the procedure of Linux's `mc146818_avoid_UIP`, `drivers/rtc/rtc-mc146818-lib.c`). The caller keeps
/// interrupts off around it. The century register is read only when the FADT names one.
pub fn attempt(century_index: Option<u8>, mut read: impl FnMut(u8) -> u8) -> Attempt {
    let sec = read(REG_SECONDS);
    if read(REG_STATUS_A) & STATUS_A_UIP != 0 {
        return Attempt::Updating;
    }
    if read(REG_SECONDS) != sec {
        return Attempt::Changed;
    }
    let raw = RtcRaw {
        sec,
        min: read(REG_MINUTES),
        hour: read(REG_HOURS),
        day: read(REG_DAY),
        month: read(REG_MONTH),
        year: read(REG_YEAR),
        century: century_index.map(&mut read),
        status_b: read(REG_STATUS_B),
    };
    if read(REG_STATUS_A) & STATUS_A_UIP != 0 {
        return Attempt::Updating;
    }
    if read(REG_SECONDS) != sec {
        return Attempt::Changed;
    }
    Attempt::Stable(raw)
}

/// The read gives up after this long, but not before [`MIN_ATTEMPTS`] tries (an update lasts about 2 ms; a second
/// that keeps changing under the reads means there is no RTC behind the ports).
pub const TIMEOUT_NS: u64 = 100_000_000;
pub const MIN_ATTEMPTS: u32 = 1000;
/// The pause after finding an update in progress (Linux `UIP_RECHECK_DELAY`, 100 us).
pub const UPDATE_RECHECK_NS: u64 = 100_000;

/// What the caller of [`Reader::step`] does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A consistent set of registers, and the clock right after the last check: the registers showed this second no
    /// later than then, so a base computed from the pair can only be late.
    Done(RtcRaw, u64),
    /// An update was in progress: pause [`UPDATE_RECHECK_NS`], then step again.
    Wait,
    /// The second changed under the read: step again at once.
    Again,
    /// No consistent set within [`MIN_ATTEMPTS`] tries and [`TIMEOUT_NS`] (both): there is no usable RTC.
    GiveUp,
}

/// The loop around [`attempt`] as a step machine: the caller does the port I/O, reads the clock and waits; this
/// counts the tries and decides when to stop.
#[derive(Clone, Copy, Debug)]
pub struct Reader {
    century_index: Option<u8>,
    /// The clock (ns) when the read began.
    start_ns: u64,
    attempts: u32,
}

impl Reader {
    /// A read that begins at `start_ns` of the caller's monotonic clock.
    pub const fn new(century_index: Option<u8>, start_ns: u64) -> Reader {
        Reader { century_index, start_ns, attempts: 0 }
    }

    /// One [`attempt`] through `read`, then one reading of the clock (`now_ns`, taken after the attempt's last
    /// check), and the decision. Interrupts off around it: the index/data port pair is not atomic.
    pub fn step(&mut self, read: impl FnMut(u8) -> u8, now_ns: impl FnOnce() -> u64) -> Step {
        let outcome = attempt(self.century_index, read);
        let now = now_ns();
        self.attempts = self.attempts.saturating_add(1);
        match outcome {
            Attempt::Stable(raw) => Step::Done(raw, now),
            _ if give_up(self.attempts, now.saturating_sub(self.start_ns)) => Step::GiveUp,
            Attempt::Updating => Step::Wait,
            Attempt::Changed => Step::Again,
        }
    }
}

/// Whether a read that made `attempts` tries over `elapsed_ns` without a consistent set stops: only after both
/// [`MIN_ATTEMPTS`] and [`TIMEOUT_NS`]. The count alone could pass in microseconds on a fast machine while an update
/// (about 2 ms) is still running; the time alone could pass in a handful of tries on a machine where a port read
/// costs a slow VM exit.
pub const fn give_up(attempts: u32, elapsed_ns: u64) -> bool {
    attempts >= MIN_ATTEMPTS && elapsed_ns >= TIMEOUT_NS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bcd(n: u8) -> u8 {
        ((n / 10) << 4) | (n % 10)
    }

    /// 2026-12-30 14:03:07 = 1798639387, in the given encoding.
    fn sample(binary: bool, h24: bool) -> RtcRaw {
        let enc = |n: u8| if binary { n } else { bcd(n) };
        RtcRaw {
            sec: enc(7),
            min: enc(3),
            hour: if h24 { enc(14) } else { enc(2) | HOUR_PM },
            day: enc(30),
            month: enc(12),
            year: enc(26),
            century: Some(enc(20)),
            status_b: if binary { STATUS_B_BINARY } else { 0 } | if h24 { STATUS_B_24H } else { 0 },
        }
    }

    const SAMPLE_SECS: u64 = 1_798_639_387;

    #[test]
    fn every_mode_combination_decodes_the_same_time() {
        for binary in [false, true] {
            for h24 in [false, true] {
                let raw = sample(binary, h24);
                assert_eq!(decode(raw), Some(SAMPLE_SECS), "binary {binary}, 24 h {h24}");
                // The other bits of status B (interrupt enables, SET, square wave, daylight saving) do not matter.
                for other in [0x01, 0x08, 0x10, 0x20, 0x40, 0x80, 0xF9] {
                    let raw = RtcRaw { status_b: raw.status_b | other, ..raw };
                    assert_eq!(decode(raw), Some(SAMPLE_SECS), "status B {:#x}", raw.status_b);
                }
            }
        }
        // What QEMU shows by default: BCD, 24 h (status B = 0x02), as literal register bytes.
        let qemu = RtcRaw {
            sec: 0x07,
            min: 0x03,
            hour: 0x14,
            day: 0x30,
            month: 0x12,
            year: 0x26,
            century: Some(0x20),
            status_b: 0x02,
        };
        assert_eq!(decode(qemu), Some(SAMPLE_SECS));
        assert_eq!(qemu, sample(false, true));
    }

    #[test]
    fn twelve_hour_mode_maps_12_am_to_0_and_12_pm_to_12() {
        let midnight = 1_798_588_800; // 2026-12-30 00:00:00
        for binary in [false, true] {
            let enc = |n: u8| if binary { n } else { bcd(n) };
            let base = RtcRaw { sec: 0, min: 0, ..sample(binary, false) };
            // (register hour 1-12, PM) -> hour of the day.
            let cases = [(12, false, 0), (1, false, 1), (11, false, 11), (12, true, 12), (1, true, 13), (11, true, 23)];
            for (h, pm, want) in cases {
                let hour = enc(h) | if pm { HOUR_PM } else { 0 };
                let got = decode(RtcRaw { hour, ..base });
                assert_eq!(got, Some(midnight + want * 3600), "binary {binary}: {h} {}", if pm { "PM" } else { "AM" });
            }
            // 0 and 13 are not hours of a 12-hour clock.
            for h in [0, 13, 23] {
                assert_eq!(decode(RtcRaw { hour: enc(h), ..base }), None, "binary {binary}: hour {h} AM");
                assert_eq!(decode(RtcRaw { hour: enc(h) | HOUR_PM, ..base }), None, "binary {binary}: hour {h} PM");
            }
        }
        // In 24-hour mode bit 7 is not a PM flag: the value is out of range.
        assert_eq!(decode(RtcRaw { hour: 0x02 | HOUR_PM, ..sample(false, true) }), None);
        assert_eq!(decode(RtcRaw { hour: 2 | HOUR_PM, ..sample(true, true) }), None);
    }

    #[test]
    fn bad_bcd_digits_are_refused_in_every_field() {
        let good = sample(false, true);
        for bad in [0x0A, 0x1F, 0xA0, 0xFF] {
            assert_eq!(decode(RtcRaw { sec: bad, ..good }), None, "sec {bad:#x}");
            assert_eq!(decode(RtcRaw { min: bad, ..good }), None, "min {bad:#x}");
            assert_eq!(decode(RtcRaw { hour: bad, ..good }), None, "hour {bad:#x}");
            assert_eq!(decode(RtcRaw { day: bad, ..good }), None, "day {bad:#x}");
            assert_eq!(decode(RtcRaw { month: bad, ..good }), None, "month {bad:#x}");
            assert_eq!(decode(RtcRaw { year: bad, ..good }), None, "year {bad:#x}");
            assert_eq!(decode(RtcRaw { century: Some(bad), ..good }), None, "century {bad:#x}");
        }
        // 12-hour BCD: the digit check comes after the PM bit is masked.
        assert_eq!(decode(RtcRaw { hour: 0x0A | HOUR_PM, ..sample(false, false) }), None);
        assert_eq!(decode(RtcRaw { hour: 0x1A, ..sample(false, false) }), None);
    }

    #[test]
    fn every_field_is_range_checked() {
        for binary in [false, true] {
            let enc = |n: u8| if binary { n } else { bcd(n) };
            let good = sample(binary, true);
            assert_eq!(decode(RtcRaw { sec: enc(59), ..good }), Some(SAMPLE_SECS + 52));
            assert_eq!(decode(RtcRaw { sec: enc(60), ..good }), None);
            assert_eq!(decode(RtcRaw { min: enc(59), ..good }), Some(SAMPLE_SECS + 56 * 60));
            assert_eq!(decode(RtcRaw { min: enc(60), ..good }), None);
            assert_eq!(decode(RtcRaw { hour: enc(23), ..good }), Some(SAMPLE_SECS + 9 * 3600));
            assert_eq!(decode(RtcRaw { hour: enc(24), ..good }), None);
            assert_eq!(decode(RtcRaw { day: enc(0), ..good }), None);
            assert_eq!(decode(RtcRaw { day: enc(31), ..good }), Some(SAMPLE_SECS + 86_400));
            assert_eq!(decode(RtcRaw { day: enc(32), ..good }), None);
            assert_eq!(decode(RtcRaw { month: enc(0), ..good }), None);
            assert_eq!(decode(RtcRaw { month: enc(13), ..good }), None);
            // The day within its month: November has 30 days, February 28 in 2026 and 29 in 2028.
            assert_eq!(decode(RtcRaw { month: enc(11), day: enc(31), ..good }), None);
            assert_eq!(decode(RtcRaw { month: enc(2), day: enc(29), ..good }), None);
            assert!(decode(RtcRaw { month: enc(2), day: enc(29), year: enc(28), ..good }).is_some());
            assert_eq!(decode(RtcRaw { century: Some(enc(18)), ..good }), None);
            // 1926 is before the epoch; 1970 is its first year.
            assert_eq!(decode(RtcRaw { century: Some(enc(19)), ..good }), None);
            let epoch = RtcRaw { sec: 0, min: 0, hour: 0, day: enc(1), month: enc(1), year: enc(70), ..good };
            assert_eq!(decode(RtcRaw { century: Some(enc(19)), ..epoch }), Some(0));
            assert_eq!(decode(RtcRaw { century: Some(enc(19)), year: enc(69), ..epoch }), None);
        }
        // Binary only: values BCD cannot express.
        let good = sample(true, true);
        assert_eq!(decode(RtcRaw { year: 100, ..good }), None);
        assert_eq!(decode(RtcRaw { century: Some(100), ..good }), None);
        assert_eq!(decode(RtcRaw { sec: 0xFF, ..good }), None);
    }

    #[test]
    fn the_century_register_or_20xx() {
        for binary in [false, true] {
            let enc = |n: u8| if binary { n } else { bcd(n) };
            let good = sample(binary, true);
            assert_eq!(decode(RtcRaw { century: None, ..good }), Some(SAMPLE_SECS), "no register: 20xx");
            // 2126-12-30 is 36524 days later (100 years with 24 leap days: 2100 is not one).
            let later = decode(RtcRaw { century: Some(enc(21)), ..good });
            assert_eq!(later, Some(SAMPLE_SECS + 36_524 * 86_400));
            assert!(decode(RtcRaw { century: Some(enc(99)), ..good }).is_some());
        }
    }

    #[test]
    fn a_missing_device_reads_as_no_time() {
        for century in [None, Some(0xFF)] {
            let floating = RtcRaw {
                sec: 0xFF,
                min: 0xFF,
                hour: 0xFF,
                day: 0xFF,
                month: 0xFF,
                year: 0xFF,
                century,
                status_b: 0xFF,
            };
            assert_eq!(decode(floating), None);
            // Whatever status B claims about the encoding.
            for status_b in [0x00, STATUS_B_24H, STATUS_B_BINARY, STATUS_B_BINARY | STATUS_B_24H] {
                assert_eq!(decode(RtcRaw { status_b, ..floating }), None, "status B {status_b:#x}");
            }
        }
        // All zeros (a device that answers nothing): day 0 and month 0.
        let zeros = RtcRaw { sec: 0, min: 0, hour: 0, day: 0, month: 0, year: 0, century: None, status_b: 0 };
        assert_eq!(decode(zeros), None);
    }

    /// The hour register as literal bytes: in 12-hour mode bit 7 is PM in both encodings, 12 AM is 0 h, 12 PM 12 h.
    #[test]
    fn twelve_hour_register_bytes() {
        let midnight = 1_798_588_800; // 2026-12-30 00:00:00
        let bcd12 = RtcRaw { sec: 0, min: 0, ..sample(false, false) };
        let bin12 = RtcRaw { sec: 0, min: 0, ..sample(true, false) };
        for (byte, want) in [(0x12, 0), (0x01, 1), (0x09, 9), (0x10, 10), (0x11, 11)] {
            assert_eq!(decode(RtcRaw { hour: byte, ..bcd12 }), Some(midnight + want * 3600), "BCD {byte:#04x}");
        }
        for (byte, want) in [(0x92, 12), (0x81, 13), (0x89, 21), (0x90, 22), (0x91, 23)] {
            assert_eq!(decode(RtcRaw { hour: byte, ..bcd12 }), Some(midnight + want * 3600), "BCD {byte:#04x}");
        }
        for (byte, want) in [(0x0C, 0), (0x01, 1), (0x0A, 10), (0x0B, 11), (0x8C, 12), (0x81, 13), (0x8B, 23)] {
            assert_eq!(decode(RtcRaw { hour: byte, ..bin12 }), Some(midnight + want * 3600), "binary {byte:#04x}");
        }
        // Not hours of a 12-hour clock: 0, 13, bad digits, with or without PM.
        for byte in [0x00, 0x80, 0x13, 0x93, 0x0A, 0x8A, 0x1A, 0x7F, 0xFF] {
            assert_eq!(decode(RtcRaw { hour: byte, ..bcd12 }), None, "BCD {byte:#04x}");
        }
        for byte in [0x00, 0x80, 0x0D, 0x8D, 0x12, 0x7F, 0xFF] {
            assert_eq!(decode(RtcRaw { hour: byte, ..bin12 }), None, "binary {byte:#04x}");
        }
    }

    /// The hour of the day a register byte means (written from the data sheet's table, apart from `decode`).
    fn hour_model(byte: u8, binary: bool, h24: bool) -> Option<u64> {
        let number = |b: u8| {
            if binary {
                Some(u64::from(b))
            } else {
                (b >> 4 <= 9 && b & 0xF <= 9).then(|| u64::from(b >> 4) * 10 + u64::from(b & 0xF))
            }
        };
        if h24 {
            return number(byte).filter(|&h| h <= 23);
        }
        let h = number(byte & 0x7F).filter(|h| (1..=12).contains(h))?;
        Some(match (h, byte & 0x80 != 0) {
            (12, false) => 0,
            (12, true) => 12,
            (h, false) => h,
            (h, true) => h + 12,
        })
    }

    /// All 256 values of the hour register in the four modes.
    #[test]
    fn every_hour_byte_in_every_mode() {
        let midnight = 1_798_588_800; // 2026-12-30 00:00:00
        for binary in [false, true] {
            for h24 in [false, true] {
                let base = RtcRaw { sec: 0, min: 0, ..sample(binary, h24) };
                let mut hours = [0u32; 24];
                for byte in 0..=255u8 {
                    let want = hour_model(byte, binary, h24);
                    let got = decode(RtcRaw { hour: byte, ..base });
                    assert_eq!(got, want.map(|h| midnight + h * 3600), "binary {binary}, 24 h {h24}: {byte:#04x}");
                    if let Some(h) = want {
                        hours[h as usize] += 1;
                    }
                }
                assert_eq!(hours, [1; 24], "binary {binary}, 24 h {h24}: each hour has exactly one register value");
            }
        }
    }

    /// Every month's last day decodes, the day after it does not, and the next month's first day is one day later:
    /// in a common year, a leap year, 2000 (a leap century year) and 2100 (not one), in both encodings.
    #[test]
    fn month_lengths_and_leap_days() {
        let lengths = |leap: bool| [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let mut checked = 0;
        for binary in [false, true] {
            let enc = |n: u8| if binary { n } else { bcd(n) };
            for (century, year, leap) in
                [(20, 26, false), (20, 28, true), (20, 0, true), (21, 0, false), (19, 99, false)]
            {
                let good = RtcRaw { century: Some(enc(century)), year: enc(year), ..sample(binary, true) };
                for (m, len) in lengths(leap).into_iter().enumerate() {
                    let month = m as u8 + 1;
                    let last = decode(RtcRaw { month: enc(month), day: enc(len), ..good });
                    assert!(last.is_some(), "{century}{year:02}-{month}-{len}");
                    assert_eq!(
                        decode(RtcRaw { month: enc(month), day: enc(len + 1), ..good }),
                        None,
                        "{month}/{}",
                        len + 1
                    );
                    let next = if month == 12 {
                        // The year register rolls over too (and the century after year 99).
                        let (c, y) = if year == 99 { (century + 1, 0) } else { (century, year + 1) };
                        RtcRaw { month: enc(1), day: enc(1), year: enc(y), century: Some(enc(c)), ..good }
                    } else {
                        RtcRaw { month: enc(month + 1), day: enc(1), ..good }
                    };
                    assert_eq!(
                        decode(next),
                        last.map(|s| s + 86_400),
                        "the day after {century}{year:02}-{month}-{len}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 2 * 5 * 12);
    }

    /// The century register as literal BCD bytes, across the two century changes a running clock can see.
    #[test]
    fn century_bytes() {
        let last = RtcRaw {
            sec: 0x59,
            min: 0x59,
            hour: 0x23,
            day: 0x31,
            month: 0x12,
            year: 0x99,
            century: Some(0x19),
            status_b: STATUS_B_24H,
        };
        assert_eq!(decode(last), Some(946_684_799), "1999-12-31 23:59:59");
        let first = RtcRaw { sec: 0, min: 0, hour: 0, day: 0x01, month: 0x01, year: 0x00, ..last };
        assert_eq!(decode(RtcRaw { century: Some(0x20), ..first }), Some(946_684_800), "2000-01-01 00:00:00");
        assert_eq!(decode(RtcRaw { century: Some(0x21), ..first }), Some(4_102_444_800), "2100-01-01 00:00:00");
        // Without the register the year is 20xx, never 19xx: 99 is 2099.
        assert_eq!(decode(RtcRaw { century: None, ..last }), Some(4_102_444_799), "2099-12-31 23:59:59");
        // The same byte in binary mode is another century (0x20 = 32): the encoding bit governs this register too.
        let binary = RtcRaw { status_b: STATUS_B_24H | STATUS_B_BINARY, ..first };
        assert_eq!(decode(RtcRaw { century: Some(20), ..binary }), Some(946_684_800));
        assert_eq!(decode(RtcRaw { century: Some(0x20), ..binary }), Some(946_684_800 + 1_200 * 31_556_952), "3200");
        assert_eq!(decode(RtcRaw { century: Some(0x18), ..first }), None, "1800");
        assert_eq!(decode(RtcRaw { century: Some(0x00), ..first }), None);
    }

    /// Every second of two days around a leap day, written into registers in each encoding and read back.
    #[test]
    fn round_trip_through_the_registers() {
        let start = DateTime { year: 2028, month: 2, day: 28, hour: 0, minute: 0, second: 0 }.unix_secs().unwrap();
        let mut checked = 0;
        for secs in (start..start + 3 * 86_400).step_by(37) {
            let t = DateTime::from_unix_secs(secs);
            for binary in [false, true] {
                for h24 in [false, true] {
                    let enc = |n: u32| if binary { n as u8 } else { bcd(n as u8) };
                    let hour = if h24 {
                        enc(t.hour)
                    } else {
                        enc(if t.hour % 12 == 0 { 12 } else { t.hour % 12 }) | if t.hour >= 12 { HOUR_PM } else { 0 }
                    };
                    let raw = RtcRaw {
                        sec: enc(t.second),
                        min: enc(t.minute),
                        hour,
                        day: enc(t.day),
                        month: enc(t.month),
                        year: enc((t.year % 100) as u32),
                        century: Some(enc((t.year / 100) as u32)),
                        status_b: if binary { STATUS_B_BINARY } else { 0 } | if h24 { STATUS_B_24H } else { 0 },
                    };
                    assert_eq!(decode(raw), Some(secs), "{t:?} binary {binary} 24 h {h24}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 25_000);
    }

    /// A CMOS for [`attempt`]: 128 registers, a log of the indices read, and a hook that runs before every read with
    /// the number of that read (from 1) and may change the registers (the device updating under the reader).
    struct Cmos<H: FnMut(usize, &mut [u8; 128])> {
        regs: [u8; 128],
        log: Vec<u8>,
        hook: H,
    }

    impl<H: FnMut(usize, &mut [u8; 128])> Cmos<H> {
        fn read(&mut self, index: u8) -> u8 {
            assert!(index < 0x80, "index {index:#x} has the NMI mask bit set");
            (self.hook)(self.log.len() + 1, &mut self.regs);
            self.log.push(index);
            self.regs[index as usize]
        }
    }

    const CENTURY_INDEX: u8 = 0x32;
    /// Status A as QEMU shows it between updates: the divider and rate bits, UIP clear.
    const STATUS_A_IDLE: u8 = 0x26;

    /// The sample time in BCD, 24 h, with every other register 0xA5 (nothing else may be read as a time field).
    fn sample_regs() -> [u8; 128] {
        let raw = sample(false, true);
        let mut regs = [0xA5; 128];
        regs[REG_SECONDS as usize] = raw.sec;
        regs[REG_MINUTES as usize] = raw.min;
        regs[REG_HOURS as usize] = raw.hour;
        regs[REG_DAY as usize] = raw.day;
        regs[REG_MONTH as usize] = raw.month;
        regs[REG_YEAR as usize] = raw.year;
        regs[REG_STATUS_A as usize] = STATUS_A_IDLE;
        regs[REG_STATUS_B as usize] = raw.status_b;
        regs[CENTURY_INDEX as usize] = bcd(20);
        regs
    }

    /// One attempt on the sample registers with `hook`; the outcome and the indices read.
    fn attempt_with(century: Option<u8>, hook: impl FnMut(usize, &mut [u8; 128])) -> (Attempt, Vec<u8>) {
        let mut cmos = Cmos { regs: sample_regs(), log: Vec::new(), hook };
        let outcome = attempt(century, |index| cmos.read(index));
        (outcome, cmos.log)
    }

    #[test]
    fn a_quiet_clock_reads_in_one_attempt_between_two_pairs_of_checks() {
        let (outcome, log) = attempt_with(Some(CENTURY_INDEX), |_, _| {});
        assert_eq!(outcome, Attempt::Stable(sample(false, true)));
        // The second, then UIP and the second again, the registers, UIP and the second again.
        assert_eq!(log, [0x00, 0x0A, 0x00, 0x02, 0x04, 0x07, 0x08, 0x09, CENTURY_INDEX, 0x0B, 0x0A, 0x00]);
        let Attempt::Stable(raw) = outcome else { unreachable!() };
        assert_eq!(decode(raw), Some(SAMPLE_SECS));

        // Without a century register none is read, and the year is taken as 20xx.
        let (outcome, log) = attempt_with(None, |_, _| {});
        assert_eq!(outcome, Attempt::Stable(RtcRaw { century: None, ..sample(false, true) }));
        assert_eq!(log, [0x00, 0x0A, 0x00, 0x02, 0x04, 0x07, 0x08, 0x09, 0x0B, 0x0A, 0x00]);
        // The century is read from the index the FADT names, whatever it is.
        let (outcome, log) = attempt_with(Some(0x7F), |_, regs| regs[0x7F] = bcd(21));
        assert_eq!(outcome, Attempt::Stable(RtcRaw { century: Some(bcd(21)), ..sample(false, true) }));
        assert_eq!(log[8], 0x7F);
    }

    #[test]
    fn only_bit_7_of_status_a_is_an_update_in_progress() {
        for status_a in 0..=u8::MAX {
            let (outcome, _) = attempt_with(None, |_, regs| regs[REG_STATUS_A as usize] = status_a);
            assert_eq!(outcome == Attempt::Updating, status_a & 0x80 != 0, "status A {status_a:#x}");
            assert_eq!(matches!(outcome, Attempt::Stable(_)), status_a & 0x80 == 0, "status A {status_a:#x}");
        }
    }

    #[test]
    fn an_update_in_progress_at_either_check_is_updating() {
        // At the first check: nothing more is read.
        let (outcome, log) = attempt_with(Some(CENTURY_INDEX), |n, regs| {
            regs[REG_STATUS_A as usize] = if n == 2 { STATUS_A_IDLE | STATUS_A_UIP } else { STATUS_A_IDLE };
        });
        assert_eq!(outcome, Attempt::Updating);
        assert_eq!(log, [0x00, 0x0A]);
        // An update that began while the registers were read: seen by the second check, the set is thrown away.
        for began_at in 3..=11 {
            let (outcome, log) = attempt_with(Some(CENTURY_INDEX), |n, regs| {
                if n == began_at {
                    regs[REG_STATUS_A as usize] |= STATUS_A_UIP;
                }
            });
            assert_eq!(outcome, Attempt::Updating, "an update that began at read {began_at}");
            assert_eq!(log.len(), 11, "an update that began at read {began_at}");
        }
        // UIP is looked at before the second: an update in progress with the second already changed is `Updating`
        // (wait), not `Changed` (spin).
        let (outcome, _) = attempt_with(None, |n, regs| {
            if n == 2 {
                regs[REG_STATUS_A as usize] |= STATUS_A_UIP;
                regs[REG_SECONDS as usize] = bcd(8);
            }
        });
        assert_eq!(outcome, Attempt::Updating);
    }

    #[test]
    fn a_second_that_changes_under_the_read_is_changed() {
        // Between the first read of the second and its re-read: the registers are not read at all.
        let (outcome, log) = attempt_with(Some(CENTURY_INDEX), |n, regs| {
            if n == 3 {
                regs[REG_SECONDS as usize] = bcd(8);
            }
        });
        assert_eq!(outcome, Attempt::Changed);
        assert_eq!(log, [0x00, 0x0A, 0x00]);
        // A whole update that fits between two checks (UIP set and clear again while the registers were read): only
        // the second tells, at the last read. Wherever it happens, the mixed set is never returned.
        for changed_at in 4..=12 {
            let (outcome, log) = attempt_with(Some(CENTURY_INDEX), |n, regs| {
                if n == changed_at {
                    // 14:03:07 -> 14:03:08, and for good measure a minute that rolled over with it.
                    regs[REG_SECONDS as usize] = bcd(8);
                    regs[REG_MINUTES as usize] = bcd(4);
                }
            });
            assert_eq!(outcome, Attempt::Changed, "a second that changed at read {changed_at}");
            assert_eq!(log.len(), 12);
        }
        // A missing device reads 0xFF everywhere: bit 7 of status A is set, so it looks like an update for ever.
        let mut cmos = Cmos { regs: [0xFF; 128], log: Vec::new(), hook: |_, _: &mut [u8; 128]| {} };
        assert_eq!(attempt(Some(CENTURY_INDEX), |index| cmos.read(index)), Attempt::Updating);
    }

    #[test]
    fn the_read_gives_up_only_after_both_the_attempts_and_the_time() {
        assert_eq!((MIN_ATTEMPTS, TIMEOUT_NS, UPDATE_RECHECK_NS), (1000, 100_000_000, 100_000));
        assert!(!give_up(0, 0));
        assert!(!give_up(MIN_ATTEMPTS - 1, u64::MAX), "the time alone is not enough");
        assert!(!give_up(u32::MAX, TIMEOUT_NS - 1), "the attempts alone are not enough");
        assert!(!give_up(MIN_ATTEMPTS, TIMEOUT_NS - 1));
        assert!(!give_up(MIN_ATTEMPTS - 1, TIMEOUT_NS));
        assert!(give_up(MIN_ATTEMPTS, TIMEOUT_NS));
        assert!(give_up(u32::MAX, u64::MAX));
    }

    /// Steps `reader` on a CMOS made by `regs` (the same registers every time), with a clock that advances
    /// `tick_ns` per attempt from `start_ns`; the step results until the first that is not `Wait` or `Again`.
    fn steps_until_the_end(mut reader: Reader, regs: [u8; 128], start_ns: u64, tick_ns: u64) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut clock = start_ns;
        loop {
            let mut cmos = Cmos { regs, log: Vec::new(), hook: |_, _: &mut [u8; 128]| {} };
            clock += tick_ns;
            let step = reader.step(|index| cmos.read(index), || clock);
            steps.push(step);
            if !matches!(step, Step::Wait | Step::Again) {
                return steps;
            }
            assert!(steps.len() < 1_000_000, "the reader never ends");
        }
    }

    #[test]
    fn a_reader_that_never_gets_a_stable_set_gives_up_at_the_later_of_the_two_bounds() {
        let mut updating = sample_regs();
        updating[REG_STATUS_A as usize] |= STATUS_A_UIP;
        // A slow machine: 1 ms per attempt. The time is up after 100 attempts, the read goes on to the 1000th.
        let steps = steps_until_the_end(Reader::new(None, 0), updating, 0, 1_000_000);
        assert_eq!(steps.len(), 1000);
        assert!(steps[..999].iter().all(|&s| s == Step::Wait));
        assert_eq!(steps[999], Step::GiveUp);
        // A fast machine: 50 us per attempt. 1000 attempts are done after 50 ms, the read goes on to 100 ms.
        let steps = steps_until_the_end(Reader::new(None, 0), updating, 0, 50_000);
        assert_eq!(steps.len(), 2000);
        assert!(steps[..1999].iter().all(|&s| s == Step::Wait));
        assert_eq!(steps[1999], Step::GiveUp);
        // The time counts from the reader's start, not from the clock's zero: 5 s after boot the same counts hold.
        let start = 5_000_000_000;
        let steps = steps_until_the_end(Reader::new(None, start), updating, start, 50_000);
        assert_eq!(steps.len(), 2000);
        // A device that is not there (0xFF everywhere) ends the same way, and a clock that stepped back does not
        // end the read early or wrap.
        let steps = steps_until_the_end(Reader::new(Some(CENTURY_INDEX), 0), [0xFF; 128], 0, 1_000_000);
        assert_eq!((steps.len(), steps[999]), (1000, Step::GiveUp));
        let mut reader = Reader::new(None, 1_000_000_000);
        for _ in 0..5000 {
            let mut cmos = Cmos { regs: updating, log: Vec::new(), hook: |_, _: &mut [u8; 128]| {} };
            assert_eq!(reader.step(|index| cmos.read(index), || 0), Step::Wait, "a clock before the start gave up");
        }
    }

    #[test]
    fn a_reader_waits_through_an_update_spins_through_a_change_and_returns_the_set_with_its_clock_reading() {
        let mut reader = Reader::new(Some(CENTURY_INDEX), 1_000);
        let order = core::cell::Cell::new(0u32);
        // First attempt: an update in progress.
        let mut cmos = Cmos {
            regs: sample_regs(),
            log: Vec::new(),
            hook: |_, regs: &mut [u8; 128]| regs[REG_STATUS_A as usize] |= STATUS_A_UIP,
        };
        assert_eq!(reader.step(|index| cmos.read(index), || 2_000), Step::Wait);
        // Second: the second changes under the read.
        let mut cmos = Cmos {
            regs: sample_regs(),
            log: Vec::new(),
            hook: |n, regs: &mut [u8; 128]| {
                if n == 12 {
                    regs[REG_SECONDS as usize] = bcd(8);
                }
            },
        };
        assert_eq!(reader.step(|index| cmos.read(index), || 3_000), Step::Again);
        // Third: quiet. The clock is read once, after the last register read.
        let mut reads = 0;
        let mut cmos = Cmos { regs: sample_regs(), log: Vec::new(), hook: |_, _: &mut [u8; 128]| {} };
        let step = reader.step(
            |index| {
                reads += 1;
                assert_eq!(order.get(), 0, "the clock was read before the last check");
                cmos.read(index)
            },
            || {
                order.set(order.get() + 1);
                4_000
            },
        );
        assert_eq!(step, Step::Done(sample(false, true), 4_000));
        assert_eq!((reads, order.get()), (12, 1));
    }

    #[test]
    fn a_stable_set_is_returned_even_past_both_bounds() {
        let mut updating = sample_regs();
        updating[REG_STATUS_A as usize] |= STATUS_A_UIP;
        let mut reader = Reader::new(None, 0);
        for _ in 0..MIN_ATTEMPTS - 1 {
            let mut cmos = Cmos { regs: updating, log: Vec::new(), hook: |_, _: &mut [u8; 128]| {} };
            assert_eq!(reader.step(|index| cmos.read(index), || TIMEOUT_NS - 1), Step::Wait);
        }
        // The 1000th attempt, long after the timeout, finds the clock quiet: that is a time, not a failure.
        let mut cmos = Cmos { regs: sample_regs(), log: Vec::new(), hook: |_, _: &mut [u8; 128]| {} };
        let late = 10 * TIMEOUT_NS;
        assert_eq!(
            reader.step(|index| cmos.read(index), || late),
            Step::Done(RtcRaw { century: None, ..sample(false, true) }, late)
        );
    }

    #[test]
    fn the_fadt_says_whether_there_is_an_rtc_and_where_its_century_is() {
        assert_eq!(CmosRtc::DEFAULT, CmosRtc { present: true, century_index: None });
        // QEMU: bit 5 clear, century register 0x32.
        assert_eq!(CmosRtc::from_fadt(false, 0x32), CmosRtc { present: true, century_index: Some(0x32) });
        // "CMOS RTC Not Present": the ports must not be used, whatever the century field says.
        assert!(!CmosRtc::from_fadt(true, 0x32).present);
        assert!(!CmosRtc::from_fadt(true, 0).present);
        for century in 0..=u8::MAX {
            for not_present in [false, true] {
                let rtc = CmosRtc::from_fadt(not_present, century);
                assert_eq!(rtc.present, !not_present);
                // 0: no century register. 0x01-0x0D: the clock's own registers. 0x80 and above: not an index (bit 7
                // of the index port is the NMI mask).
                let expected = (0x0E..=0x7F).contains(&century).then_some(century);
                assert_eq!(rtc.century_index, expected, "CENTURY {century:#x}");
            }
        }
        assert_eq!(CmosRtc::from_fadt(false, 0).century_index, None);
        assert_eq!(CmosRtc::from_fadt(false, 0x0D).century_index, None);
        assert_eq!(CmosRtc::from_fadt(false, 0x0E).century_index, Some(0x0E));
        assert_eq!(CmosRtc::from_fadt(false, 0x7F).century_index, Some(0x7F));
        assert_eq!(CmosRtc::from_fadt(false, 0x80).century_index, None);
        assert_eq!(CmosRtc::from_fadt(false, 0xFF).century_index, None);
    }
}
