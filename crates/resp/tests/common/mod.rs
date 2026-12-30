//! Test helpers: owned parse results, request builders, and a strict test-only RESP3 reply decoder.

#![allow(dead_code)]

use resp::{Arg, Limits, Parsed, ProtoError, Resume, parse, parse_resumed};

/// Argument capacity used by the tests.
pub const CAP: usize = 64;

/// [`Parsed`] with owned arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    Incomplete(usize),
    Command(Vec<Vec<u8>>, usize),
    Empty(usize),
}

/// Parses with capacity `CAP` and a scratch buffer of `limits.max_inline` bytes.
pub fn run(input: &[u8], limits: &Limits) -> Result<Out, ProtoError> {
    let mut scratch = vec![0u8; limits.max_inline];
    run_with::<CAP>(input, limits, &mut scratch)
}

pub fn run_with<const N: usize>(input: &[u8], limits: &Limits, scratch: &mut [u8]) -> Result<Out, ProtoError> {
    let mut argv = [Arg::default(); N];
    let parsed = parse(input, limits, scratch, &mut argv)?;
    Ok(owned(parsed, input, limits, scratch, &argv))
}

/// [`run_with`] through `parse_resumed`, with an argument array that holds nothing of the earlier calls.
pub fn run_resumed(input: &[u8], limits: &Limits, scratch: &mut [u8], resume: &mut Resume) -> Result<Out, ProtoError> {
    let mut argv = [Arg::default(); CAP];
    let parsed = parse_resumed(input, limits, scratch, &mut argv, resume);
    if !matches!(parsed, Ok(Parsed::Incomplete { .. })) {
        assert_eq!(*resume, Resume::default(), "not reset after {parsed:?}");
    }
    Ok(owned(parsed?, input, limits, scratch, &argv))
}

fn owned(parsed: Parsed, input: &[u8], limits: &Limits, scratch: &[u8], argv: &[Arg]) -> Out {
    match parsed {
        Parsed::Incomplete { min_len } => {
            assert!(min_len > input.len(), "min_len {min_len} not above the input's {}", input.len());
            Out::Incomplete(min_len)
        }
        Parsed::Command { argc, consumed } => {
            assert!(argc >= 1 && argc <= argv.len().min(limits.max_args));
            assert!(consumed > 0 && consumed <= input.len());
            Out::Command(argv[..argc].iter().map(|a| a.get(input, scratch).to_vec()).collect(), consumed)
        }
        Parsed::Empty { consumed } => {
            assert!(consumed > 0 && consumed <= input.len());
            Out::Empty(consumed)
        }
    }
}

/// Default limits.
pub fn lim() -> Limits {
    Limits::DEFAULT
}

/// Parses `input` with default limits and expects exactly one whole command.
pub fn cmd(input: &[u8]) -> Vec<Vec<u8>> {
    match run(input, &lim()) {
        Ok(Out::Command(args, consumed)) => {
            assert_eq!(consumed, input.len(), "{:?}", input.escape_ascii().to_string());
            args
        }
        other => panic!("{:?}: {other:?}", input.escape_ascii().to_string()),
    }
}

/// Parses `input` with default limits and expects an error.
pub fn err(input: &[u8]) -> ProtoError {
    err_with(input, &lim())
}

pub fn err_with(input: &[u8], limits: &Limits) -> ProtoError {
    match run(input, limits) {
        Err(e) => e,
        other => panic!("{:?}: {other:?}", input.escape_ascii().to_string()),
    }
}

/// `args` as owned vectors.
pub fn v(args: &[&[u8]]) -> Vec<Vec<u8>> {
    args.iter().map(|a| a.to_vec()).collect()
}

/// `args` as a multibulk request.
pub fn multibulk(args: &[Vec<u8>]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// A decoded reply.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Simple(Vec<u8>),
    Error(Vec<u8>),
    Int(i64),
    Bulk(Vec<u8>),
    NullBulk,
    NullArray,
    Array(Vec<Value>),
    Null,
    Bool(bool),
    /// The text, compared exactly (the encoder's job is the text).
    Double(Vec<u8>),
    BigNumber(Vec<u8>),
    BulkError(Vec<u8>),
    Verbatim([u8; 3], Vec<u8>),
    Map(Vec<(Value, Value)>),
    Set(Vec<Value>),
    /// The attribute's pairs and the value they describe.
    Attribute(Vec<(Value, Value)>, Box<Value>),
    Push(Vec<Value>),
}

/// Decodes one reply from the front of `input` strictly (exact lengths, CRLF everywhere, canonical integers).
/// `Ok(None)`: incomplete. `Err`: malformed.
pub fn decode(input: &[u8]) -> Result<Option<(Value, usize)>, String> {
    let mut pos = 0;
    match value(input, &mut pos)? {
        Some(v) => Ok(Some((v, pos))),
        None => Ok(None),
    }
}

/// Decodes exactly one whole reply.
pub fn decode_all(input: &[u8]) -> Value {
    match decode(input) {
        Ok(Some((v, n))) if n == input.len() => v,
        other => panic!("{:?}: {other:?}", input.escape_ascii().to_string()),
    }
}

fn line<'a>(input: &'a [u8], pos: &mut usize) -> Result<Option<&'a [u8]>, String> {
    let rest = &input[*pos..];
    let Some(cr) = rest.iter().position(|&b| b == b'\r') else {
        if rest.contains(&b'\n') {
            return Err("bare LF".into());
        }
        return Ok(None);
    };
    match rest.get(cr + 1) {
        None => Ok(None),
        Some(b'\n') => {
            *pos += cr + 2;
            Ok(Some(&rest[..cr]))
        }
        Some(_) => Err("CR without LF".into()),
    }
}

fn int(text: &[u8]) -> Result<i64, String> {
    let s = std::str::from_utf8(text).map_err(|e| e.to_string())?;
    let v: i64 = s.parse().map_err(|_| format!("bad integer {s:?}"))?;
    if v.to_string() != s {
        return Err(format!("non-canonical integer {s:?}"));
    }
    Ok(v)
}

fn len(text: &[u8]) -> Result<usize, String> {
    usize::try_from(int(text)?).map_err(|_| "negative length".to_string())
}

fn blob(input: &[u8], pos: &mut usize, n: usize) -> Result<Option<Vec<u8>>, String> {
    let Some(end) = pos.checked_add(n) else { return Err("length overflow".into()) };
    if input.len() < end + 2 {
        return Ok(None);
    }
    if &input[end..end + 2] != b"\r\n" {
        return Err("blob not followed by CRLF".into());
    }
    let data = input[*pos..end].to_vec();
    *pos = end + 2;
    Ok(Some(data))
}

fn values(input: &[u8], pos: &mut usize, n: usize) -> Result<Option<Vec<Value>>, String> {
    let mut out = Vec::new();
    for _ in 0..n {
        match value(input, pos)? {
            Some(v) => out.push(v),
            None => return Ok(None),
        }
    }
    Ok(Some(out))
}

fn pairs(input: &[u8], pos: &mut usize, n: usize) -> Result<Option<Vec<(Value, Value)>>, String> {
    let Some(flat) = values(input, pos, n.checked_mul(2).ok_or("overflow")?)? else { return Ok(None) };
    let mut it = flat.into_iter();
    let mut out = Vec::new();
    while let (Some(k), Some(v)) = (it.next(), it.next()) {
        out.push((k, v));
    }
    Ok(Some(out))
}

fn is_double(text: &[u8]) -> bool {
    if matches!(text, b"inf" | b"-inf" | b"nan") {
        return true;
    }
    let s = text.strip_prefix(b"-").unwrap_or(text);
    let (mantissa, exp) = match s.iter().position(|&c| c == b'e' || c == b'E') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let (int_part, frac) = match mantissa.iter().position(|&c| c == b'.') {
        Some(i) => (&mantissa[..i], Some(&mantissa[i + 1..])),
        None => (mantissa, None),
    };
    let digits = |d: &[u8]| !d.is_empty() && d.iter().all(u8::is_ascii_digit);
    digits(int_part)
        && frac.is_none_or(digits)
        && exp.is_none_or(|e| digits(e.strip_prefix(b"+").or_else(|| e.strip_prefix(b"-")).unwrap_or(e)))
}

fn value(input: &[u8], pos: &mut usize) -> Result<Option<Value>, String> {
    let Some(&kind) = input.get(*pos) else { return Ok(None) };
    let start = *pos;
    *pos += 1;
    let Some(text) = line(input, pos)? else {
        *pos = start;
        return Ok(None);
    };
    let text = text.to_vec();
    let out = match kind {
        b'+' => Some(Value::Simple(text)),
        b'-' => Some(Value::Error(text)),
        b':' => Some(Value::Int(int(&text)?)),
        b'$' if text == b"-1" => Some(Value::NullBulk),
        b'*' if text == b"-1" => Some(Value::NullArray),
        b'$' => blob(input, pos, len(&text)?)?.map(Value::Bulk),
        b'!' => blob(input, pos, len(&text)?)?.map(Value::BulkError),
        b'=' => match blob(input, pos, len(&text)?)? {
            None => None,
            Some(d) if d.len() >= 4 && d[3] == b':' => Some(Value::Verbatim([d[0], d[1], d[2]], d[4..].to_vec())),
            Some(_) => return Err("verbatim without fmt:".into()),
        },
        b'_' if text.is_empty() => Some(Value::Null),
        b'#' if text == b"t" => Some(Value::Bool(true)),
        b'#' if text == b"f" => Some(Value::Bool(false)),
        b',' if is_double(&text) => Some(Value::Double(text)),
        b'(' if {
            let u = text.strip_prefix(b"-").unwrap_or(&text);
            !u.is_empty() && u.iter().all(u8::is_ascii_digit)
        } =>
        {
            Some(Value::BigNumber(text))
        }
        b'*' => values(input, pos, len(&text)?)?.map(Value::Array),
        b'~' => values(input, pos, len(&text)?)?.map(Value::Set),
        b'>' => values(input, pos, len(&text)?)?.map(Value::Push),
        b'%' => pairs(input, pos, len(&text)?)?.map(Value::Map),
        b'|' => match pairs(input, pos, len(&text)?)? {
            None => None,
            Some(attrs) => value(input, pos)?.map(|v| Value::Attribute(attrs, Box::new(v))),
        },
        _ => return Err(format!("bad element {:?}", input[start..*pos].escape_ascii().to_string())),
    };
    if out.is_none() {
        *pos = start;
    }
    Ok(out)
}
