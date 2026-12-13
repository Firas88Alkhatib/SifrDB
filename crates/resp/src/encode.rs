//! The reply encoder: RESP3 types, and their RESP2 forms chosen by the connection's protocol version.

use core::fmt;

use crate::num::{DOUBLE_MAX_LEN, INT_MAX_LEN, fmt_int, format_double};

/// The connection's protocol version (`HELLO 2` / `HELLO 3`; RESP2 until a `HELLO 3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    /// RESP2: RESP3-only types are sent in their RESP2 forms (see each [`Encoder`] method).
    Resp2,
    /// RESP3.
    Resp3,
}

/// Why an element was not written. Nothing was written in either case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// The buffer has fewer than `needed` bytes left; `needed` is the whole element's size. Retry in a buffer with
    /// that much room.
    NoRoom { needed: usize },
    /// A length or count whose element size does not fit a `usize` (e.g. a RESP2 map of more than `usize::MAX / 2`
    /// pairs). Caller bug.
    Overflow,
    /// Text that the type cannot carry: CR or LF in a simple string or error (also a RESP2 bulk error), a big number
    /// that is not `-?[0-9]+`, a verbatim format that is not 3 bytes or holds CR, LF or `:`. Caller bug.
    InvalidText,
    /// The type has no RESP2 form (attributes): the caller must not send it on a RESP2 connection.
    NotInResp2,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::NoRoom { needed } => write!(f, "no room for a {needed}-byte reply element"),
            EncodeError::Overflow => f.write_str("reply element size overflows"),
            EncodeError::InvalidText => f.write_str("text the reply type cannot carry"),
            EncodeError::NotInResp2 => f.write_str("reply type has no RESP2 form"),
        }
    }
}

impl core::error::Error for EncodeError {}

/// A position in the output, from [`Encoder::mark`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark(usize);

const CRLF: &[u8] = b"\r\n";

/// Writes reply elements into a caller-provided buffer. Each method writes one whole element (an aggregate's header
/// alone for `array`/`map`/`set`/`attribute`/`push`; the caller writes its elements after it) or nothing.
pub struct Encoder<'b> {
    buf: &'b mut [u8],
    len: usize,
    proto: Proto,
}

impl<'b> Encoder<'b> {
    /// An encoder writing to the front of `buf`.
    #[inline]
    pub fn new(buf: &'b mut [u8], proto: Proto) -> Self {
        Self { buf, len: 0, proto }
    }

    /// The protocol version.
    #[inline]
    pub fn proto(&self) -> Proto {
        self.proto
    }

    /// Bytes written.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Nothing written.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Room left.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.len
    }

    /// The bytes written.
    #[inline]
    pub fn written(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// The current position, to [`rollback`](Self::rollback) a partly written aggregate.
    #[inline]
    pub fn mark(&self) -> Mark {
        Mark(self.len)
    }

    /// Drops everything written after `mark` (a later mark of this encoder is ignored).
    #[inline]
    pub fn rollback(&mut self, mark: Mark) {
        self.len = self.len.min(mark.0);
    }

    /// Writes `parts` back to back, all or nothing.
    #[inline]
    fn put(&mut self, parts: &[&[u8]]) -> Result<(), EncodeError> {
        let needed = parts.iter().try_fold(0usize, |n, p| n.checked_add(p.len()));
        let needed = needed.ok_or(EncodeError::Overflow)?;
        let Some(dst) = self.buf.get_mut(self.len..).and_then(|rest| rest.get_mut(..needed)) else {
            return Err(EncodeError::NoRoom { needed });
        };
        let mut at = 0;
        for p in parts {
            dst[at..at + p.len()].copy_from_slice(p);
            at += p.len();
        }
        self.len += needed;
        Ok(())
    }

    /// `<prefix><n>\r\n`.
    #[inline]
    fn header(&mut self, prefix: u8, n: usize) -> Result<(), EncodeError> {
        let mut digits = [0; INT_MAX_LEN + 1];
        self.put(&[&[prefix], fmt_int(false, n as u64, &mut digits), CRLF])
    }

    /// `<prefix><len>\r\n<head><data>\r\n`.
    #[inline]
    fn blob(&mut self, prefix: u8, head: &[u8], data: &[u8]) -> Result<(), EncodeError> {
        let len = head.len().checked_add(data.len()).ok_or(EncodeError::Overflow)?;
        let mut digits = [0; INT_MAX_LEN + 1];
        self.put(&[&[prefix], fmt_int(false, len as u64, &mut digits), CRLF, head, data, CRLF])
    }

    fn line(&mut self, prefix: u8, text: &[u8]) -> Result<(), EncodeError> {
        if text.iter().any(|&b| b == b'\r' || b == b'\n') {
            return Err(EncodeError::InvalidText);
        }
        self.put(&[&[prefix], text, CRLF])
    }

    /// Simple string `+text`; [`EncodeError::InvalidText`] if it holds CR or LF.
    pub fn simple(&mut self, text: &[u8]) -> Result<(), EncodeError> {
        self.line(b'+', text)
    }

    /// Simple error `-text` (e.g. `ERR ...`); [`EncodeError::InvalidText`] if it holds CR or LF (Redis replaces them
    /// with spaces: do that before calling if the text comes from a client).
    pub fn error(&mut self, text: &[u8]) -> Result<(), EncodeError> {
        self.line(b'-', text)
    }

    /// Integer `:v`.
    #[inline]
    pub fn integer(&mut self, v: i64) -> Result<(), EncodeError> {
        let mut digits = [0; INT_MAX_LEN + 1];
        self.put(&[b":", fmt_int(v < 0, v.unsigned_abs(), &mut digits), CRLF])
    }

    /// Bulk string `$len\r\ndata\r\n` (binary-safe).
    #[inline]
    pub fn bulk(&mut self, data: &[u8]) -> Result<(), EncodeError> {
        self.blob(b'$', &[], data)
    }

    /// The header `$len\r\n` of a bulk string streamed in pieces: write exactly `len` payload bytes after it with
    /// [`raw`](Self::raw) (in chunks as room frees up), then [`bulk_end`](Self::bulk_end). Same in both versions.
    #[inline]
    pub fn bulk_header(&mut self, len: usize) -> Result<(), EncodeError> {
        self.header(b'$', len)
    }

    /// Writes `bytes` as they are, all or nothing: a chunk of a streamed bulk payload. The caller keeps the stream
    /// well-formed.
    #[inline]
    pub fn raw(&mut self, bytes: &[u8]) -> Result<(), EncodeError> {
        self.put(&[bytes])
    }

    /// The CRLF that ends a streamed bulk string.
    #[inline]
    pub fn bulk_end(&mut self) -> Result<(), EncodeError> {
        self.put(&[CRLF])
    }

    /// Null: RESP3 `_`; RESP2 the null bulk string `$-1`.
    pub fn null(&mut self) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.put(&[b"_\r\n"]),
            Proto::Resp2 => self.put(&[b"$-1\r\n"]),
        }
    }

    /// Null in place of an array: RESP3 `_`; RESP2 the null array `*-1`.
    pub fn null_array(&mut self) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.put(&[b"_\r\n"]),
            Proto::Resp2 => self.put(&[b"*-1\r\n"]),
        }
    }

    /// Array header `*n`; write `n` elements after it.
    #[inline]
    pub fn array(&mut self, n: usize) -> Result<(), EncodeError> {
        self.header(b'*', n)
    }

    /// Boolean: RESP3 `#t` / `#f`; RESP2 the integer 1 / 0.
    pub fn boolean(&mut self, v: bool) -> Result<(), EncodeError> {
        match (self.proto, v) {
            (Proto::Resp3, true) => self.put(&[b"#t\r\n"]),
            (Proto::Resp3, false) => self.put(&[b"#f\r\n"]),
            (Proto::Resp2, v) => self.integer(i64::from(v)),
        }
    }

    /// Double: RESP3 `,text`; RESP2 a bulk string of the same text ([`format_double`]).
    pub fn double(&mut self, v: f64) -> Result<(), EncodeError> {
        let mut buf = [0; DOUBLE_MAX_LEN];
        let text = format_double(v, &mut buf);
        match self.proto {
            Proto::Resp3 => self.put(&[b",", text, CRLF]),
            Proto::Resp2 => self.bulk(text),
        }
    }

    /// Big number `(digits` (`-?[0-9]+`, else [`EncodeError::InvalidText`]); RESP2 a bulk string of the digits.
    pub fn big_number(&mut self, digits: &[u8]) -> Result<(), EncodeError> {
        let unsigned = digits.strip_prefix(b"-").unwrap_or(digits);
        if unsigned.is_empty() || !unsigned.iter().all(u8::is_ascii_digit) {
            return Err(EncodeError::InvalidText);
        }
        match self.proto {
            Proto::Resp3 => self.put(&[b"(", digits, CRLF]),
            Proto::Resp2 => self.bulk(digits),
        }
    }

    /// Bulk error `!len\r\ntext\r\n` (binary-safe); RESP2 a simple error `-text` (so CR or LF there is
    /// [`EncodeError::InvalidText`]).
    pub fn bulk_error(&mut self, text: &[u8]) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.blob(b'!', &[], text),
            Proto::Resp2 => self.error(text),
        }
    }

    /// Verbatim string `=len\r\nfmt:text\r\n` (`format` 3 bytes without CR, LF or `:`, e.g. `txt`, `mkd`, else
    /// [`EncodeError::InvalidText`]; `len` counts the `fmt:` prefix); RESP2 a bulk string of `text` alone.
    pub fn verbatim(&mut self, format: &[u8], text: &[u8]) -> Result<(), EncodeError> {
        let &[a, b, c] = format else { return Err(EncodeError::InvalidText) };
        if format.iter().any(|&x| matches!(x, b'\r' | b'\n' | b':')) {
            return Err(EncodeError::InvalidText);
        }
        match self.proto {
            Proto::Resp3 => self.blob(b'=', &[a, b, c, b':'], text),
            Proto::Resp2 => self.bulk(text),
        }
    }

    /// Map header `%n` (`n` key-value pairs follow); RESP2 an array of `2n` elements (keys and values alternating).
    pub fn map(&mut self, n: usize) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.header(b'%', n),
            Proto::Resp2 => self.header(b'*', n.checked_mul(2).ok_or(EncodeError::Overflow)?),
        }
    }

    /// Set header `~n`; RESP2 an array header.
    pub fn set(&mut self, n: usize) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.header(b'~', n),
            Proto::Resp2 => self.header(b'*', n),
        }
    }

    /// Attribute header `|n` (`n` key-value pairs, then the reply they describe); RESP2 has none:
    /// [`EncodeError::NotInResp2`].
    pub fn attribute(&mut self, n: usize) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.header(b'|', n),
            Proto::Resp2 => Err(EncodeError::NotInResp2),
        }
    }

    /// Push header `>n` (out-of-band data such as pub/sub messages); RESP2 an array header.
    pub fn push(&mut self, n: usize) -> Result<(), EncodeError> {
        match self.proto {
            Proto::Resp3 => self.header(b'>', n),
            Proto::Resp2 => self.header(b'*', n),
        }
    }
}
