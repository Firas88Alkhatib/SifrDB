//! The request parser: multibulk (`*N` of `$len` bulk strings) and inline (a text line split like `sdssplitargs`).

use core::fmt;

use crate::num::parse_i64;

/// Bounds on one request, checked on announced lengths before the data arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Longest bulk argument (Redis `proto-max-bulk-len`); longer → [`ProtoError::InvalidBulkLength`].
    pub max_bulk_len: usize,
    /// Most arguments per request (also capped by the argument array's capacity); more →
    /// [`ProtoError::TooManyArgs`].
    pub max_args: usize,
    /// Longest inline request (its `\n` must be among the first `max_inline` bytes) and longest `*N` / `$len` header
    /// line (its `\r` must be among the first `max_inline` bytes of the line); Redis `PROTO_INLINE_MAX_SIZE`.
    pub max_inline: usize,
    /// Longest whole request in bytes (headers, data and line ends); longer → [`ProtoError::FrameTooBig`]. Redis's
    /// counterpart is its query buffer limit.
    pub max_frame: usize,
}

impl Limits {
    /// Redis's inline and header line limit, `PROTO_INLINE_MAX_SIZE` (64 KiB).
    pub const INLINE_MAX: usize = 64 * 1024;

    /// SifrDB's defaults, smaller than Redis's (512 MiB bulk strings, 1 GiB query buffer) because a request is held
    /// whole in a core's receive buffer: 16 MiB per bulk string, 1024 arguments, 64 KiB inline, 32 MiB per request.
    pub const DEFAULT: Limits =
        Limits { max_bulk_len: 16 << 20, max_args: 1024, max_inline: Self::INLINE_MAX, max_frame: 32 << 20 };
}

impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A protocol violation. The connection cannot continue after one (the next request boundary is unknown): reply
/// `-ERR <Display text>` and close it. The variants up to [`ProtoError::UnbalancedQuotes`] are Redis's own errors with
/// its exact text; the rest are SifrDB's (Redis has no such check, or does it differently).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtoError {
    /// `*N` count not a canonical integer, or above `i32::MAX`.
    InvalidMultibulkLength,
    /// `$len` not a canonical integer, negative (`$-1` included) or above [`Limits::max_bulk_len`].
    InvalidBulkLength,
    /// A multibulk element does not start with `$`; holds the byte found.
    ExpectedDollar(u8),
    /// No `\r` within [`Limits::max_inline`] bytes of the `*N` line.
    TooBigMbulkCount,
    /// No `\r` within [`Limits::max_inline`] bytes of a `$len` line.
    TooBigBulkCount,
    /// No `\n` within the first [`Limits::max_inline`] bytes of an inline request.
    TooBigInline,
    /// A NUL byte in an inline request line.
    NulInInline,
    /// An inline quote is not closed, or a closing quote is followed by something other than whitespace.
    UnbalancedQuotes,
    /// SifrDB: a `\r` not followed by `\n` after a header line, or bulk data not followed by `\r\n` (Redis skips two
    /// bytes there without looking at them).
    ExpectedCrlf,
    /// SifrDB: more arguments than [`Limits::max_args`] or the argument array holds.
    TooManyArgs,
    /// SifrDB: the request is longer than [`Limits::max_frame`].
    FrameTooBig,
    /// Caller bug, not the peer's: the scratch buffer is too small for an inline request's unescaped arguments (one
    /// of [`Limits::max_inline`] bytes is always enough).
    ScratchTooSmall,
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match *self {
            ProtoError::InvalidMultibulkLength => "invalid multibulk length",
            ProtoError::InvalidBulkLength => "invalid bulk length",
            ProtoError::ExpectedDollar(c) => {
                // Redis prints the byte with `%c` and replaces CR and LF in error replies with spaces; other
                // non-printable bytes (NUL, controls, DEL, non-ASCII) become `?` here.
                let c = match c {
                    b'\r' | b'\n' => ' ',
                    0x20..=0x7e => char::from(c),
                    _ => '?',
                };
                return write!(f, "Protocol error: expected '$', got '{c}'");
            }
            ProtoError::TooBigMbulkCount => "too big mbulk count string",
            ProtoError::TooBigBulkCount => "too big bulk count string",
            ProtoError::TooBigInline => "too big inline request",
            ProtoError::NulInInline => "NUL byte in inline request",
            ProtoError::UnbalancedQuotes => "unbalanced quotes in request",
            ProtoError::ExpectedCrlf => "expected CRLF",
            ProtoError::TooManyArgs => "too many arguments",
            ProtoError::FrameTooBig => "request too big",
            ProtoError::ScratchTooSmall => return f.write_str("internal error: inline scratch buffer too small"),
        };
        write!(f, "Protocol error: {msg}")
    }
}

impl core::error::Error for ProtoError {}

/// One argument of a parsed request: a byte range of the input, or of the scratch buffer for an inline argument that
/// needed unescaping. Offsets rather than slices, so the caller's argument array is not tied to the borrows of one
/// request's input and scratch buffer and can be reused for the next request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arg {
    /// Start offset, with [`Arg::IN_SCRATCH`] set for the scratch buffer (no slice starts at or above `isize::MAX`,
    /// so the top bit is free).
    start: usize,
    len: usize,
}

impl Arg {
    const IN_SCRATCH: usize = 1 << (usize::BITS - 1);

    #[inline]
    fn input(start: usize, len: usize) -> Self {
        Self { start, len }
    }

    #[inline]
    fn scratch(start: usize, len: usize) -> Self {
        Self { start: start | Self::IN_SCRATCH, len }
    }

    /// The argument was unescaped into the scratch buffer (else it is a slice of the input).
    #[inline]
    pub fn in_scratch(self) -> bool {
        self.start & Self::IN_SCRATCH != 0
    }

    /// Its byte range in the input or the scratch buffer.
    #[inline]
    pub fn range(self) -> core::ops::Range<usize> {
        let start = self.start & !Self::IN_SCRATCH;
        start..start + self.len
    }

    /// Its bytes; `input` and `scratch` must be the ones given to [`parse`] (other buffers give other bytes, or an
    /// empty slice when the range is out of bounds).
    #[inline]
    pub fn get<'a>(self, input: &'a [u8], scratch: &'a [u8]) -> &'a [u8] {
        let src = if self.in_scratch() { scratch } else { input };
        src.get(self.range()).unwrap_or(&[])
    }
}

/// The outcome of [`parse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed {
    /// The input holds no whole request yet; nothing is consumed. The request needs at least `min_len` bytes of input
    /// in total (always more than the input has): calling again with less gives `Incomplete` again, so the caller can
    /// wait for that much (a large bulk string is then parsed once, not once per arriving segment).
    Incomplete { min_len: usize },
    /// One request: its arguments are `argv[..argc]` (`argc >= 1`); the next request starts `consumed` bytes into
    /// the input.
    Command { argc: usize, consumed: usize },
    /// A request with no command (`*0`, `*-1`, an empty or blank inline line); skip `consumed` bytes.
    Empty { consumed: usize },
}

/// Parses the request at the front of `input` (the bytes received so far) into `argv`, with at most
/// `min(argv.len(), limits.max_args)` arguments (more: [`ProtoError::TooManyArgs`]). The caller owns `argv` and
/// reuses it across requests, so nothing is initialized per call; after `Command { argc, .. }` the arguments are
/// `argv[..argc]` ([`Arg::get`]), other slots are unspecified. Multibulk arguments are ranges of `input` (no copy);
/// inline arguments are ranges of `input` when they are one run of its bytes (unquoted, or quoted without escapes),
/// else they are unescaped into `scratch`, which must hold [`Limits::max_inline`] bytes to be always large enough. Pipelined
/// requests: call again on `&input[consumed..]`. Errors: [`ProtoError`] (close the connection).
///
/// `input` must be contiguous: a request that wraps around a ring buffer has to be linearized first. So the caller's
/// receive buffer must hold [`Limits::max_frame`] bytes, and an `Incomplete { min_len }` larger than that buffer
/// (possible only with a larger `max_frame`) must be treated as an error: the request can never fit.
#[inline]
pub fn parse(input: &[u8], limits: &Limits, scratch: &mut [u8], argv: &mut [Arg]) -> Result<Parsed, ProtoError> {
    match input.first() {
        None => Ok(Parsed::Incomplete { min_len: 1 }),
        Some(b'*') => multibulk(input, limits, argv),
        Some(_) => inline(input, limits, scratch, argv),
    }
}

/// Where a header line (`*N` or `$len`) ends.
enum Line {
    /// The `\r` is at this index and a `\n` follows.
    End(usize),
    /// No end yet; the input must grow to at least this many bytes.
    Incomplete(usize),
    /// No `\r` within the line limit.
    TooBig,
}

/// Finds the end of the header line starting at `start`: Redis looks for the `\r` and then for one more byte.
#[inline]
fn line_end(input: &[u8], start: usize, max: usize) -> Result<Line, ProtoError> {
    let end = start.saturating_add(max).min(input.len());
    let window = input.get(start..end).unwrap_or(&[]);
    match window.iter().position(|&b| b == b'\r') {
        Some(i) => {
            let cr = start + i;
            match input.get(cr + 1) {
                Some(b'\n') => Ok(Line::End(cr)),
                Some(_) => Err(ProtoError::ExpectedCrlf),
                None => Ok(Line::Incomplete(cr + 2)),
            }
        }
        None if window.len() == max => Ok(Line::TooBig),
        None => Ok(Line::Incomplete(input.len() + 1)),
    }
}

/// Fast path for the common `*N` / `$len` line at `pos`: 1 to 18 digits without a leading zero (or `0` alone), then
/// CRLF, the CR within the line limit. Returns the value and the index after the LF; `None` sends the caller down the
/// general path (`line_end` + `parse_i64`), which then gives the same value or the precise error or `Incomplete`.
#[inline(always)]
fn fast_head(input: &[u8], pos: usize, max: usize) -> Option<(u64, usize)> {
    let digits = input.get(pos + 1..)?;
    let mut v = 0u64;
    let mut i = 0;
    while let Some(&c) = digits.get(i) {
        if !c.is_ascii_digit() || i == 18 {
            break;
        }
        v = v * 10 + u64::from(c - b'0');
        i += 1;
    }
    // The CR is at `1 + i` from the line start: within the first `max` bytes, as `line_end` requires.
    let canonical = i == 1 || (i > 1 && digits[0] != b'0');
    (canonical && 1 + i < max && digits.get(i..i + 2) == Some(b"\r\n")).then_some((v, pos + 1 + i + 2))
}

/// How far a request of which only a prefix has arrived is parsed, for [`parse_resumed`]. The default: nothing yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resume {
    /// Start of the first argument that was not whole yet.
    pos: usize,
    /// Arguments from `pos` on; 0 while the `*N` line has not been read.
    left: usize,
}

impl Resume {
    /// Bytes of the shortest argument, `$0\r\n\r\n`.
    const MIN_ARG: usize = 6;

    /// After `Incomplete { min_len }` for `input`: how many more bytes (at least 1) a receiver that must not go past
    /// the end of this request may take from the stream; `front` is what of the stream it can look at (it may hold more
    /// behind that). Not a number to wait for: whatever has arrived, up to this many, is worth parsing.
    ///
    /// The larger of two bounds: what the announced arguments need at least, within [`Limits::max_frame`]; and, while
    /// a header line has no `\r` yet, `front` through its first one, within [`Limits::max_inline`] bytes of line. An
    /// inline request: `front` through its first `\n`. Of a request that is malformed further on it may go past the
    /// error (the connection is closed then anyway).
    pub fn take(&self, input: &[u8], front: &[u8], min_len: usize, limits: &Limits) -> usize {
        let through = |front: &[u8], end: u8| front.iter().position(|&b| b == end).map_or(front.len(), |i| i + 1);
        if input.first().or(front.first()).is_some_and(|&b| b != b'*') {
            return through(front, b'\n').max(1);
        }
        let announced = self.least_len(min_len).min(limits.max_frame).max(min_len).saturating_sub(input.len()).max(1);
        // The header line of the argument at `pos` (of the request at 0). With its `\r` there it is the body, or only
        // the line's `\n`, that is missing.
        let line = input.get(self.pos..).unwrap_or(&[]);
        if line.contains(&b'\r') {
            return announced;
        }
        let room = limits.max_inline.saturating_sub(line.len());
        announced.max(through(&front[..front.len().min(room)], b'\r'))
    }

    /// The least length of the whole request (at least `min_len`), as far as its arguments are announced.
    #[inline]
    fn least_len(&self, min_len: usize) -> usize {
        match self.left.checked_sub(1) {
            Some(after) => {
                min_len.max(self.pos.saturating_add(Self::MIN_ARG)).saturating_add(after.saturating_mul(Self::MIN_ARG))
            }
            None => min_len,
        }
    }
}

/// [`parse`] for a request that arrives in pieces: the same result for the same `input`, but the arguments that were
/// whole in the previous call are not parsed again. `resume` is the request's state: default for a new request, then
/// left alone between calls; it is default again after anything but `Incomplete`. `input` must start with the bytes of
/// the previous call (it only grew), with the same `limits` and `argv.len()`; anything else gives a wrong result or
/// error, never a panic.
///
/// `argv` need not survive between calls: a request finished by a later call than its first is parsed once more, whole,
/// to fill it. Inline requests (one short line) always start over.
pub fn parse_resumed(
    input: &[u8],
    limits: &Limits,
    scratch: &mut [u8],
    argv: &mut [Arg],
    resume: &mut Resume,
) -> Result<Parsed, ProtoError> {
    // Default again on every return but the `Incomplete` below.
    let Resume { mut pos, mut left } = core::mem::take(resume);
    if input.first() != Some(&b'*') {
        return parse(input, limits, scratch, argv);
    }
    let resumed = left > 0;
    if !resumed {
        (left, pos) = match multibulk_head(input, limits, argv.len())? {
            Head::Args(count, next) => (count, next),
            Head::Done(parsed) => return Ok(parsed),
        };
    }
    let mut argc = 0;
    while left > 0 {
        match argument(input, pos, limits)? {
            Step::Whole(arg, next) => {
                // Always there: `multibulk_head` checked the count.
                if !resumed && let Some(slot) = argv.get_mut(argc) {
                    *slot = arg;
                }
                argc += 1;
                left -= 1;
                pos = next;
            }
            Step::Incomplete(min_len) => {
                *resume = Resume { pos, left };
                return Ok(Parsed::Incomplete { min_len });
            }
        }
    }
    if resumed { multibulk(input, limits, argv) } else { Ok(Parsed::Command { argc, consumed: pos }) }
}

/// What the `*N` line says.
enum Head {
    /// This many arguments (at least one, within the limits), the first at this index.
    Args(usize, usize),
    /// Not whole yet, or no arguments: the outcome.
    Done(Parsed),
}

/// Reads the `*N\r\n` line at the front of `input`, for an argument array of `slots`.
#[inline(always)]
fn multibulk_head(input: &[u8], limits: &Limits, slots: usize) -> Result<Head, ProtoError> {
    let (count, pos) = match fast_head(input, 0, limits.max_inline) {
        // At most 18 digits: fits an i64.
        Some((n, next)) => (n as i64, next),
        None => {
            let cr = match line_end(input, 0, limits.max_inline)? {
                Line::End(cr) => cr,
                Line::Incomplete(min_len) => return Ok(Head::Done(Parsed::Incomplete { min_len })),
                Line::TooBig => return Err(ProtoError::TooBigMbulkCount),
            };
            (input.get(1..cr).and_then(parse_i64).ok_or(ProtoError::InvalidMultibulkLength)?, cr + 2)
        }
    };
    if count > i64::from(i32::MAX) {
        return Err(ProtoError::InvalidMultibulkLength);
    }
    if pos > limits.max_frame {
        return Err(ProtoError::FrameTooBig);
    }
    if count <= 0 {
        return Ok(Head::Done(Parsed::Empty { consumed: pos }));
    }
    // 1..=i32::MAX fits a usize on every target this crate builds for.
    let count = count as usize;
    if count > limits.max_args.min(slots) {
        return Err(ProtoError::TooManyArgs);
    }
    Ok(Head::Args(count, pos))
}

/// One argument of a multibulk request.
enum Step {
    /// The argument, and the index after its CRLF.
    Whole(Arg, usize),
    /// Not whole yet; the input must grow to at least this many bytes.
    Incomplete(usize),
}

/// Reads the argument (`$len\r\n<len bytes>\r\n`) at `pos`.
#[inline(always)]
fn argument(input: &[u8], pos: usize, limits: &Limits) -> Result<Step, ProtoError> {
    #[cfg(test)]
    tests::STEPS.with(|s| s.set(s.get() + 1));
    let fast = if input.get(pos) == Some(&b'$') { fast_head(input, pos, limits.max_inline) } else { None };
    let (len, data) = match fast {
        Some(head) => head,
        None => {
            let cr = match line_end(input, pos, limits.max_inline)? {
                Line::End(cr) => cr,
                Line::Incomplete(min_len) => return Ok(Step::Incomplete(min_len)),
                Line::TooBig => return Err(ProtoError::TooBigBulkCount),
            };
            // `cr >= pos`, so the line has at least its `\r`.
            let head = input[pos];
            if head != b'$' {
                return Err(ProtoError::ExpectedDollar(head));
            }
            match input.get(pos + 1..cr).and_then(parse_i64) {
                Some(n) if n >= 0 => (n as u64, cr + 2),
                _ => return Err(ProtoError::InvalidBulkLength),
            }
        }
    };
    if len > limits.max_bulk_len as u64 {
        return Err(ProtoError::InvalidBulkLength);
    }
    // At most `max_bulk_len`, a usize.
    let len = len as usize;
    let end = data
        .checked_add(len)
        .and_then(|e| e.checked_add(2))
        .filter(|&e| e <= limits.max_frame)
        .ok_or(ProtoError::FrameTooBig)?;
    let Some(crlf) = input.get(end - 2..end) else {
        return Ok(Step::Incomplete(end));
    };
    if crlf != b"\r\n" {
        return Err(ProtoError::ExpectedCrlf);
    }
    Ok(Step::Whole(Arg::input(data, len), end))
}

/// `*N\r\n` followed by N × `$len\r\n<len bytes>\r\n` (Redis `processMultibulkBuffer`).
#[inline]
fn multibulk(input: &[u8], limits: &Limits, argv: &mut [Arg]) -> Result<Parsed, ProtoError> {
    let (count, mut pos) = match multibulk_head(input, limits, argv.len())? {
        Head::Args(count, next) => (count, next),
        Head::Done(parsed) => return Ok(parsed),
    };
    let Some(slots) = argv.get_mut(..count) else { return Err(ProtoError::TooManyArgs) };
    for slot in slots {
        match argument(input, pos, limits)? {
            Step::Whole(arg, next) => {
                *slot = arg;
                pos = next;
            }
            Step::Incomplete(min_len) => return Ok(Parsed::Incomplete { min_len }),
        }
    }
    Ok(Parsed::Command { argc: count, consumed: pos })
}

/// A line up to `\n` split like Redis `sdssplitargs` (Redis `processInlineBuffer`).
fn inline(input: &[u8], limits: &Limits, scratch: &mut [u8], argv: &mut [Arg]) -> Result<Parsed, ProtoError> {
    let window = &input[..input.len().min(limits.max_inline)];
    let nl = match window.iter().position(|&b| b == b'\n' || b == 0) {
        Some(i) if window[i] == 0 => return Err(ProtoError::NulInInline),
        Some(i) => i,
        None if window.len() == limits.max_inline => return Err(ProtoError::TooBigInline),
        None => return Ok(Parsed::Incomplete { min_len: input.len() + 1 }),
    };
    let consumed = nl + 1;
    if consumed > limits.max_frame {
        return Err(ProtoError::FrameTooBig);
    }
    let line = &input[..nl];
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let cap = limits.max_args.min(argv.len());
    let argc = split_args(line, scratch, &mut argv[..cap])?;
    Ok(if argc == 0 { Parsed::Empty { consumed } } else { Parsed::Command { argc, consumed } })
}

/// C `isspace` in the C locale.
#[inline]
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

#[inline]
fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The argument being built.
#[derive(Clone, Copy)]
enum Token {
    /// No byte yet.
    Empty,
    /// `line[start..end]` so far, verbatim.
    Run(usize, usize),
    /// The first `n` bytes of the remaining scratch buffer.
    Spilled(usize),
}

/// Builds tokens out of the line or, once a token is not one run of line bytes, out of the scratch buffer. The line
/// starts at offset 0 of the input.
struct Builder<'l, 's> {
    line: &'l [u8],
    scratch: &'s mut [u8],
    /// Scratch bytes taken by finished arguments.
    used: usize,
    token: Token,
}

impl Builder<'_, '_> {
    /// Appends `line[i]` verbatim.
    #[inline]
    fn take(&mut self, i: usize) -> Result<(), ProtoError> {
        self.token = match self.token {
            Token::Empty => Token::Run(i, i + 1),
            Token::Run(s, e) if e == i => Token::Run(s, e + 1),
            _ => return self.byte(self.line[i]),
        };
        Ok(())
    }

    /// Appends a byte that is not `line[i]` verbatim (an escape, or a byte after a skipped quote).
    fn byte(&mut self, b: u8) -> Result<(), ProtoError> {
        let free = self.scratch.get_mut(self.used..).unwrap_or(&mut []);
        let n = match self.token {
            Token::Empty => 0,
            Token::Run(s, e) => {
                let run = &self.line[s..e];
                free.get_mut(..run.len()).ok_or(ProtoError::ScratchTooSmall)?.copy_from_slice(run);
                run.len()
            }
            Token::Spilled(n) => n,
        };
        *free.get_mut(n).ok_or(ProtoError::ScratchTooSmall)? = b;
        self.token = Token::Spilled(n + 1);
        Ok(())
    }

    /// Ends the current token.
    fn finish(&mut self) -> Arg {
        match core::mem::replace(&mut self.token, Token::Empty) {
            Token::Empty => Arg::input(0, 0),
            Token::Run(s, e) => Arg::input(s, e - s),
            Token::Spilled(n) => {
                let arg = Arg::scratch(self.used, n);
                self.used += n;
                arg
            }
        }
    }
}

/// Redis `sdssplitargs` over a line without NUL bytes (the end of the slice plays the C string's NUL).
/// Returns the number of arguments written to `argv` (more than fit: [`ProtoError::TooManyArgs`]).
fn split_args(line: &[u8], scratch: &mut [u8], argv: &mut [Arg]) -> Result<usize, ProtoError> {
    let at = |i: usize| line.get(i).copied().unwrap_or(0);
    let len = line.len();
    let mut b = Builder { line, scratch, used: 0, token: Token::Empty };
    let mut argc = 0;
    let mut p = 0;
    loop {
        while p < len && is_space(line[p]) {
            p += 1;
        }
        if p == len {
            return Ok(argc);
        }
        let (mut in_double, mut in_single) = (false, false);
        loop {
            let c = at(p);
            let mut done = false;
            if in_double {
                if c == b'\\'
                    && at(p + 1) == b'x'
                    && let (Some(hi), Some(lo)) = (hex_value(at(p + 2)), hex_value(at(p + 3)))
                {
                    b.byte(hi * 16 + lo)?;
                    p += 3;
                } else if c == b'\\' && p + 1 < len {
                    p += 1;
                    b.byte(match line[p] {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'b' => 0x08,
                        b'a' => 0x07,
                        other => other,
                    })?;
                } else if c == b'"' {
                    // The closing quote must be followed by whitespace or the end.
                    if p + 1 < len && !is_space(line[p + 1]) {
                        return Err(ProtoError::UnbalancedQuotes);
                    }
                    done = true;
                } else if p == len {
                    return Err(ProtoError::UnbalancedQuotes);
                } else {
                    b.take(p)?;
                }
            } else if in_single {
                if c == b'\\' && at(p + 1) == b'\'' {
                    p += 1;
                    b.byte(b'\'')?;
                } else if c == b'\'' {
                    if p + 1 < len && !is_space(line[p + 1]) {
                        return Err(ProtoError::UnbalancedQuotes);
                    }
                    done = true;
                } else if p == len {
                    return Err(ProtoError::UnbalancedQuotes);
                } else {
                    b.take(p)?;
                }
            } else if p == len {
                done = true;
            } else {
                match c {
                    b' ' | b'\n' | b'\r' | b'\t' => done = true,
                    b'"' => in_double = true,
                    b'\'' => in_single = true,
                    _ => b.take(p)?,
                }
            }
            if p < len {
                p += 1;
            }
            if done {
                break;
            }
        }
        *argv.get_mut(argc).ok_or(ProtoError::TooManyArgs)? = b.finish();
        argc += 1;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::{cell::Cell, format, println, vec, vec::Vec};

    use proptest::prelude::*;

    use super::*;

    std::thread_local! {
        /// Calls of `argument` on this thread.
        pub(super) static STEPS: Cell<usize> = const { Cell::new(0) };
    }

    /// The kernel's linearization of one request that is already queued whole: takes as many bytes in total as `parse`
    /// (given `min_len`) says, parses, until it is a command. Returns the parse calls and argument steps.
    fn receive(
        request: &[u8],
        argv: &mut [Arg],
        mut parse: impl FnMut(&[u8], &mut [Arg]) -> (Parsed, usize),
    ) -> (usize, usize) {
        let (mut have, mut calls) = (1, 0);
        let before = STEPS.get();
        loop {
            calls += 1;
            match parse(&request[..have], argv) {
                (Parsed::Incomplete { min_len }, hint) => {
                    assert!(have < min_len && min_len <= hint && hint <= request.len(), "{have} {min_len} {hint}");
                    have = hint;
                }
                (parsed, _) => {
                    let argc = argv.len();
                    assert_eq!(parsed, Parsed::Command { argc, consumed: request.len() });
                    return (calls, STEPS.get() - before);
                }
            }
        }
    }

    /// The work for a request of 1000 arguments is linear: each argument is walked at most twice, plus one step per
    /// call for the argument that is not whole; and a call is needed at most twice per argument.
    #[test]
    fn a_resumed_request_of_many_arguments_costs_linear_work() {
        const ARGS: usize = 1000;
        for len in [0, 1, 8, 13, 100, 300, 5000] {
            let mut request = format!("*{ARGS}\r\n").into_bytes();
            for _ in 0..ARGS {
                request.extend_from_slice(format!("${len}\r\n").as_bytes());
                request.resize(request.len() + len, b'x');
                request.extend_from_slice(b"\r\n");
            }
            let limits = Limits::DEFAULT;
            let mut argv = vec![Arg::default(); ARGS];
            let mut resume = Resume::default();
            let (calls, steps) = receive(&request, &mut argv, |input, argv| {
                let parsed = parse_resumed(input, &limits, &mut [], argv, &mut resume).unwrap();
                let hint = if let Parsed::Incomplete { min_len } = parsed {
                    input.len() + resume.take(input, &request[input.len()..], min_len, &limits)
                } else {
                    0
                };
                (parsed, hint)
            });
            assert!(argv.iter().all(|a| a.range().len() == len && request[a.range()].iter().all(|&b| b == b'x')));
            let (old_calls, old_steps) = receive(&request, &mut argv, |input, argv| {
                let parsed = parse(input, &limits, &mut [], argv).unwrap();
                (parsed, if let Parsed::Incomplete { min_len } = parsed { min_len } else { 0 })
            });
            println!("{ARGS} x {len} bytes: {calls} calls, {steps} steps; from the start {old_calls}, {old_steps}");
            assert!(calls <= 2 * ARGS + 16, "{len}: {calls} calls");
            assert!(steps <= 2 * ARGS + calls, "{len}: {steps} steps in {calls} calls");
            assert!(old_steps > 100 * steps, "{len}: the counter counts nothing: {old_steps} against {steps}");
        }
    }

    #[test]
    fn the_least_length_adds_the_shortest_arguments_and_saturates() {
        let hint = |pos, left, min_len| Resume { pos, left }.least_len(min_len);
        assert_eq!(Resume::default().least_len(3), 3);
        assert_eq!(hint(10, 1, 11), 16);
        assert_eq!(hint(10, 1, 40), 40);
        assert_eq!(hint(10, 3, 11), 28);
        assert_eq!(hint(10, 3, 40), 52);
        assert_eq!(hint(usize::MAX - 1, 1, 5), usize::MAX);
        assert_eq!(hint(10, usize::MAX, 5), usize::MAX);
        assert_eq!(hint(10, 2, usize::MAX), usize::MAX);
    }

    /// What may be taken in each state of a header line and a body, `front` holding more requests.
    #[test]
    fn take_ends_at_the_line_the_body_or_the_limits() {
        let limits = Limits { max_inline: 10, max_frame: 60, ..Limits::DEFAULT };
        let take = |input: &[u8], front: &[u8]| {
            let mut resume = Resume::default();
            match parse_resumed(input, &limits, &mut [0; 16], &mut [Arg::default(); 99], &mut resume) {
                Ok(Parsed::Incomplete { min_len }) => resume.take(input, front, min_len, &limits),
                other => panic!("{other:?}"),
            }
        };
        // The `*N` line: through the `\r`, all there is, the `\n` alone, within `max_inline`.
        assert_eq!(take(b"", b"*1\r\n$1\r\n"), 3);
        assert_eq!(take(b"*", b"1\r\n$1\r\n"), 2);
        assert_eq!(take(b"*", b"000"), 3);
        assert_eq!(take(b"*1\r", b"\n$4\r\nPING\r\n"), 1);
        assert_eq!(take(b"*00", b"0000000000000000\r"), 7);
        // A `$len` line of the last argument: at least the shortest argument, or through a later `\r`.
        assert_eq!(take(b"*1\r\n", b"$4\r\nPING\r\n*1\r\n"), 6);
        assert_eq!(take(b"*1\r\n$", b"000000000000000"), 9);
        assert_eq!(take(b"*1\r\n$0000000", b"0\r\r"), 2);
        // Its CR is there: the LF, then the body, whatever `front` holds.
        assert_eq!(take(b"*1\r\n$000020\r", b"\nxxxxxxxxxxxxxxxxxxxxxx"), 1);
        assert_eq!(take(b"*1\r\n$4\r\nPING\r", b"\n*1\r\n"), 1);
        assert_eq!(take(b"*1\r\n$4\r\nPI", b"NG\r\n*1\r\n"), 4);
        // Arguments behind it, up to `max_frame`.
        assert_eq!(take(b"*3\r\n$4\r\nPI", b"NG"), 4 + 12);
        assert_eq!(take(b"*99\r\n$4\r\nPI", b"NG"), 60 - 11);
        // Inline: through the `\n`.
        assert_eq!(take(b"", b"GET\r\nGET\r\n"), 5);
        assert_eq!(take(b"GE", b"T k"), 3);
    }

    /// A header line of `max_inline` bytes without a `\r` costs a few calls, plus one per arriving segment, and
    /// nothing is taken past the byte at which it is refused.
    #[test]
    fn a_header_line_that_never_ends_costs_a_call_per_segment() {
        let limits = Limits::DEFAULT;
        for (start, want) in [(&b"*"[..], ProtoError::TooBigMbulkCount), (b"*1\r\n$", ProtoError::TooBigBulkCount)] {
            let mut stream = start.to_vec();
            stream.resize(limits.max_inline + 5000, b'1');
            for segment in [stream.len(), 1460] {
                let mut resume = Resume::default();
                let (mut have, mut arrived, mut segments, mut calls, mut scanned) = (0, 0, 0, 0, 0);
                let err = loop {
                    calls += 1;
                    scanned += have;
                    match parse_resumed(&stream[..have], &limits, &mut [], &mut [Arg::default(); 4], &mut resume) {
                        Ok(Parsed::Incomplete { min_len }) => {
                            if have == arrived {
                                arrived = (arrived + segment).min(stream.len());
                                segments += 1;
                            }
                            let front = &stream[have..arrived];
                            have += resume.take(&stream[..have], front, min_len, &limits).min(front.len());
                        }
                        Ok(other) => panic!("{other:?}"),
                        Err(e) => break e,
                    }
                };
                println!("{} + {segment}: {calls} calls over {scanned} bytes", start.escape_ascii());
                assert_eq!((err, have), (want, start.len() - 1 + limits.max_inline));
                assert!(calls <= segments + 4, "{calls} calls for {segments} segments");
                assert!(scanned <= (segments + 1) * limits.max_inline, "{scanned} bytes scanned");
            }
        }
    }

    /// A state that does not belong to the input (a caller bug) gives some result, never a panic.
    #[test]
    fn a_foreign_resume_state_does_not_panic() {
        let limits = Limits { max_inline: 8, ..Limits::DEFAULT };
        for input in [&b""[..], b"*", b"*1\r\n$1\r\na\r\n", b"PING\r\n", b"*0\r\n"] {
            for pos in [0, 1, 4, 11, 12, 500, usize::MAX - 9, usize::MAX] {
                for left in [1, 2, usize::MAX] {
                    let mut resume = Resume { pos, left };
                    assert!(resume.take(input, b"a\r", 1, &limits) > 0);
                    let _ = parse_resumed(input, &limits, &mut [0; 8], &mut [Arg::default(); 2], &mut resume);
                }
            }
        }
    }

    /// The general path for a header line at 0: `line_end` + `parse_i64`, as `multibulk` runs it without the fast path.
    fn model(input: &[u8], max: usize) -> Option<(i64, usize)> {
        match line_end(input, 0, max) {
            Ok(Line::End(cr)) => parse_i64(&input[1..cr]).map(|v| (v, cr + 2)),
            _ => None,
        }
    }

    const TAILS: &[&[u8]] = &[b"\r\n", b"\r", b"", b"\rx", b"\n", b"x\r\n", b" \r\n"];

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        /// Whenever the fast path answers, the general path gives the same value and end; and it answers for the
        /// common case (canonical non-negative, at most 18 digits, CRLF, within the limit).
        #[test]
        fn fast_head_agrees_with_the_general_path(
            prefix in prop::sample::select(&b"*$"[..]),
            sign in prop::option::of(Just(b'-')),
            digits in prop::collection::vec(prop_oneof![4 => b'0'..=b'9', 1 => Just(b'0')], 1..22),
            tail in prop::sample::select(TAILS),
            more in prop::collection::vec(any::<u8>(), 0..4),
            max in 1usize..26,
        ) {
            let mut input = Vec::from([prefix]);
            input.extend(sign);
            input.extend_from_slice(&digits);
            input.extend_from_slice(tail);
            input.extend_from_slice(&more);
            let fast = fast_head(&input, 0, max);
            let general = model(&input, max);
            if let Some((v, next)) = fast {
                prop_assert_eq!(Some((v as i64, next)), general);
            }
            let common = sign.is_none()
                && input[1 + digits.len()..].starts_with(b"\r\n")
                && digits.len() <= 18
                && (digits.len() == 1 || digits[0] != b'0')
                && 1 + digits.len() < max;
            prop_assert_eq!(fast.is_some(), common, "{:?}", input);
        }
    }
}
