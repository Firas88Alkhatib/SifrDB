//! Number parsing and formatting without allocation: Redis's `string2ll`, integer digits, and the reply text of a
//! double.

use core::fmt::Write;

/// Redis `string2ll` (`src/util.c`): a canonical decimal `i64`. Rejects the empty string, 21 bytes or more, a leading
/// `+`, spaces, leading zeros (only `0` itself may start with `0`, so `-0` and `01` fail), a lone `-` and overflow.
pub(crate) fn parse_i64(s: &[u8]) -> Option<i64> {
    if s.is_empty() || s.len() >= 21 {
        return None;
    }
    if s == b"0" {
        return Some(0);
    }
    let (negative, digits) = match s {
        [b'-', rest @ ..] => (true, rest),
        _ => (false, s),
    };
    let (&first, rest) = digits.split_first()?;
    if !(b'1'..=b'9').contains(&first) {
        return None;
    }
    let mut v = u64::from(first - b'0');
    for &c in rest {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    if negative {
        // `v` up to 2^63: `i64::MIN` wraps to itself.
        if v > i64::MAX as u64 + 1 { None } else { Some((v as i64).wrapping_neg()) }
    } else {
        i64::try_from(v).ok()
    }
}

/// Room for any `i64` or `u64` in decimal (`-9223372036854775808` and `18446744073709551615` are 20 bytes).
pub(crate) const INT_MAX_LEN: usize = 20;

/// Writes `mag` (with a `-` if `negative`) right-aligned into `buf`; returns the digits.
#[inline]
pub(crate) fn fmt_int(negative: bool, mut mag: u64, buf: &mut [u8; INT_MAX_LEN + 1]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if negative {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

/// Longest text [`format_double`] produces: core prints `f64` without an exponent, so the smallest subnormal is
/// `0.` + 323 zeros + its digits (17 at most) and the largest finite value 309 digits; both fit, with the sign.
pub const DOUBLE_MAX_LEN: usize = 352;

/// Fixed-capacity `fmt::Write` sink.
struct Sink<'b> {
    buf: &'b mut [u8; DOUBLE_MAX_LEN],
    len: usize,
}

impl Write for Sink<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(core::fmt::Error)?;
        self.buf.get_mut(self.len..end).ok_or(core::fmt::Error)?.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// The reply text of a double, as Redis's `d2string` and the RESP3 grammar
/// (`,<int>[.<digits>][e|E[sign]digits]`): `nan` for every NaN (never `-nan`), `inf` and `-inf`, `0` and `-0`,
/// integral values as integers (`1.0` → `1`), others the shortest text that reads back as the same value (core's
/// `Display`, which never uses an exponent and never starts with `.`). Returns the bytes written to the front of
/// `buf`. The same text is the bulk string of a RESP2 double reply.
///
/// The text is valid RESP3 and reads back as the same value, but it is not byte-identical to Redis's (`fpconv_dtoa`)
/// for very large or very small magnitudes: Redis switches to exponent notation there, where this prints every digit
/// (`1000…0`, up to 352 bytes). Clients parse both to the same double.
pub fn format_double(v: f64, buf: &mut [u8; DOUBLE_MAX_LEN]) -> &[u8] {
    let text: &[u8] = if v.is_nan() {
        b"nan"
    } else if v == f64::INFINITY {
        b"inf"
    } else if v == f64::NEG_INFINITY {
        b"-inf"
    } else {
        let mut sink = Sink { buf, len: 0 };
        // Cannot fail: `DOUBLE_MAX_LEN` holds every finite `f64` (tested for the extremes); an error would leave a
        // prefix, so fall back to the exact-but-long scientific text, which is always short.
        if write!(sink, "{v}").is_ok() {
            let len = sink.len;
            return &buf[..len];
        }
        sink.len = 0;
        let _ = write!(sink, "{v:e}");
        let len = sink.len;
        return &buf[..len];
    };
    buf[..text.len()].copy_from_slice(text);
    &buf[..text.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string2ll_accepts_only_canonical_decimals() {
        for (s, v) in [
            (&b"0"[..], 0),
            (b"1", 1),
            (b"-1", -1),
            (b"10", 10),
            (b"9223372036854775807", i64::MAX),
            (b"-9223372036854775808", i64::MIN),
        ] {
            assert_eq!(parse_i64(s), Some(v), "{:?}", core::str::from_utf8(s));
        }
        for s in [
            &b""[..],
            b"-",
            b"+5",
            b"05",
            b"00",
            b"-0",
            b"-01",
            b" 5",
            b"5 ",
            b"5a",
            b"a",
            b"1.0",
            b"9223372036854775808",
            b"-9223372036854775809",
            b"18446744073709551616",
            b"99999999999999999999",
            b"000000000000000000001",
            b"--1",
        ] {
            assert_eq!(parse_i64(s), None, "{:?}", core::str::from_utf8(s));
        }
    }

    #[test]
    fn integers_format_like_core() {
        let mut buf = [0; INT_MAX_LEN + 1];
        for v in [0i64, 1, -1, 9, 10, -10, 123456789, i64::MAX, i64::MIN] {
            let mut expected = [0u8; 32];
            let mut s = Sink2 { buf: &mut expected, len: 0 };
            write!(s, "{v}").unwrap();
            let len = s.len;
            assert_eq!(fmt_int(v < 0, v.unsigned_abs(), &mut buf), &expected[..len]);
        }
        assert_eq!(fmt_int(false, u64::MAX, &mut buf), b"18446744073709551615");
    }

    struct Sink2<'b> {
        buf: &'b mut [u8; 32],
        len: usize,
    }

    impl Write for Sink2<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
            self.len += s.len();
            Ok(())
        }
    }

    #[test]
    fn doubles_follow_redis_d2string() {
        let mut buf = [0; DOUBLE_MAX_LEN];
        for (v, text) in [
            (f64::NAN, &b"nan"[..]),
            (-f64::NAN, b"nan"),
            (f64::INFINITY, b"inf"),
            (f64::NEG_INFINITY, b"-inf"),
            (0.0, b"0"),
            (-0.0, b"-0"),
            (1.0, b"1"),
            (-3.0, b"-3"),
            (1.5, b"1.5"),
            (0.1, b"0.1"),
            (-0.001, b"-0.001"),
            (1e17, b"100000000000000000"),
        ] {
            assert_eq!(format_double(v, &mut buf), text, "{v}");
        }
    }

    #[test]
    fn extreme_doubles_fit_without_the_fallback() {
        let mut buf = [0; DOUBLE_MAX_LEN];
        for v in [f64::MAX, f64::MIN, f64::MIN_POSITIVE, -f64::MIN_POSITIVE, 5e-324, -5e-324, -1.2345678901234567e-300]
        {
            let text = format_double(v, &mut buf);
            assert!(!text.contains(&b'e'), "{v} used the fallback");
            let s = core::str::from_utf8(text).unwrap();
            assert_eq!(s.parse::<f64>().unwrap().to_bits(), v.to_bits());
        }
    }
}
