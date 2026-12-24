//! Redis's glob-style pattern matching (`stringmatchlen` of Redis's `util.c`, case-sensitive), for KEYS: `*` any run
//! of bytes, `?` one byte, `[abc]`, `[^abc]`, `[a-z]` (a reversed range counts as its swap) one byte of a class, `\x`
//! the byte `x`. Byte-exact with Redis, quirks included: an empty subject matches only an empty pattern (KEYS `*`
//! still lists the empty key: Redis skips the match for a pattern of exactly `*`, [`keys_match`]); an unterminated
//! class runs to the pattern's end; a trailing `\` is a literal; a match that would pass more than 1000 groups of `*`
//! fails (Redis's recursion limit).
//!
//! Iterative (the last `*` is the only backtracking point, which is enough for patterns whose other tokens match one
//! byte each), so its stack use is constant; checked against a direct port of Redis's recursion in the tests.

/// Groups of `*` a match may pass (Redis's nesting limit).
const MAX_STARS: usize = 1000;

/// Whether `token`, the token at `pat[p]` (not `*`), matches `c`; and where the next token starts.
#[inline]
fn token(pat: &[u8], p: usize, c: u8) -> (bool, usize) {
    let m = pat.len();
    match pat[p] {
        b'?' => (true, p + 1),
        b'[' => {
            let mut q = p + 1;
            let not = q < m && pat[q] == b'^';
            if not {
                q += 1;
            }
            let mut hit = false;
            loop {
                if q >= m {
                    // Unterminated: the class ends with the pattern.
                    q -= 1;
                    break;
                }
                if pat[q] == b'\\' && m - q >= 2 {
                    q += 1;
                    hit |= pat[q] == c;
                } else if pat[q] == b']' {
                    break;
                } else if m - q >= 3 && pat[q + 1] == b'-' {
                    let (a, b) = (pat[q], pat[q + 2]);
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    q += 2;
                    hit |= (lo..=hi).contains(&c);
                } else {
                    hit |= pat[q] == c;
                }
                q += 1;
            }
            (hit != not, q + 1)
        }
        b'\\' if m - p >= 2 => (pat[p + 1] == c, p + 2),
        x => (x == c, p + 1),
    }
}

/// Whether `s` matches the glob `pat` (module docs).
pub fn matches(pat: &[u8], s: &[u8]) -> bool {
    let (m, n) = (pat.len(), s.len());
    if n == 0 {
        return m == 0;
    }
    let (mut p, mut i) = (0usize, 0usize);
    // The last `*`: the token after it and the subject byte it is tried at.
    let mut star: Option<(usize, usize)> = None;
    let mut stars = 0usize;
    while i < n {
        if p < m && pat[p] == b'*' {
            while p < m && pat[p] == b'*' {
                p += 1;
            }
            if p == m {
                return true;
            }
            stars += 1;
            if stars > MAX_STARS {
                return false;
            }
            star = Some((p, i));
            continue;
        }
        if p < m {
            let (hit, next) = token(pat, p, s[i]);
            if hit {
                p = next;
                i += 1;
                continue;
            }
        }
        match star {
            Some((sp, si)) => {
                star = Some((sp, si + 1));
                p = sp;
                i = si + 1;
            }
            None => return false,
        }
    }
    while p < m && pat[p] == b'*' {
        p += 1;
    }
    p == m
}

/// KEYS's test of a key: a pattern of exactly `*` lists every key (the empty one too), else [`matches`].
#[inline]
pub fn keys_match(pat: &[u8], key: &[u8]) -> bool {
    pat == b"*" || matches(pat, key)
}
