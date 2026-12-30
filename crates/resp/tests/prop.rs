//! Property tests: multibulk round trip, every split point, pipelining, arbitrary bytes (no panic, progress,
//! prefix consistency, honest `min_len` hints), resumed parsing against parsing from the start, inline quoting round
//! trip, and encoder output decoding back in both protocol versions (all or nothing under any buffer size).

mod common;

use common::{CAP, Out, Value, decode_all, multibulk, run_resumed, run_with};
use proptest::prelude::*;
use resp::{DOUBLE_MAX_LEN, EncodeError, Encoder, Limits, Proto, ProtoError, Resume, format_double};

fn lim() -> Limits {
    Limits::DEFAULT
}

fn scratch() -> Vec<u8> {
    vec![0; Limits::INLINE_MAX]
}

fn arg() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        prop::collection::vec(any::<u8>(), 0..40),
        prop::collection::vec(prop::sample::select(b"\r\n\0$*\"' a".to_vec()), 0..12),
    ]
}

fn args() -> impl Strategy<Value = Vec<Vec<u8>>> {
    prop::collection::vec(arg(), 1..10)
}

/// A request, whole or with a few of its bytes replaced, removed or inserted (often still well-formed at the front).
fn maybe_broken() -> impl Strategy<Value = Vec<u8>> {
    let byte = prop::sample::select(b"\r\n$*0123-a\0".to_vec());
    let edits = prop::collection::vec((any::<prop::sample::Index>(), 0u8..3, byte), 0..4);
    (args(), edits).prop_map(|(args, edits)| {
        let mut input = multibulk(&args);
        for (at, kind, b) in edits {
            let at = at.index(input.len());
            match kind {
                0 => input[at] = b,
                1 => input.insert(at, b),
                _ => drop(input.remove(at)),
            }
        }
        input
    })
}

/// The parse result of every prefix `input[..k]`, `k` in `0..=input.len()`.
fn all_prefixes(input: &[u8], limits: &Limits, scratch: &mut [u8]) -> Vec<Result<Out, ProtoError>> {
    (0..=input.len()).map(|k| run_with::<CAP>(&input[..k], limits, scratch)).collect()
}

/// Every prefix gives `Incomplete` or the same result as the whole input, and an `Incomplete { min_len }` holds for
/// every longer prefix shorter than `min_len`.
fn check_prefixes(results: &[Result<Out, ProtoError>]) -> Result<(), TestCaseError> {
    let whole = results.last().unwrap();
    for (k, r) in results.iter().enumerate() {
        match r {
            Ok(Out::Incomplete(min_len)) => {
                prop_assert!(*min_len > k);
                for (j, later) in results.iter().enumerate().take(*min_len).skip(k) {
                    prop_assert!(matches!(later, Ok(Out::Incomplete(_))), "prefix {j} < min_len {min_len}: {later:?}");
                }
            }
            other => prop_assert_eq!(other, whole, "prefix {}", k),
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// (1) Encoded multibulk requests parse back exactly, consuming the whole request.
    #[test]
    fn multibulk_round_trip(args in args()) {
        let input = multibulk(&args);
        prop_assert_eq!(run_with::<CAP>(&input, &lim(), &mut scratch()), Ok(Out::Command(args, input.len())));
    }

    /// (2) Every prefix of a request is `Incomplete` with an honest hint; the whole request gives the command.
    #[test]
    fn every_split_point_is_incomplete_until_the_end(args in args()) {
        let input = multibulk(&args);
        let results = all_prefixes(&input, &lim(), &mut scratch());
        prop_assert_eq!(results.last().unwrap(), &Ok(Out::Command(args, input.len())));
        for r in &results[..input.len()] {
            prop_assert!(matches!(r, Ok(Out::Incomplete(m)) if *m <= input.len()), "{r:?}");
        }
        check_prefixes(&results)?;
    }

    /// (2, 3) A stream of pipelined requests (multibulk, inline, empty) fed in random chunks: the receiver loop sees
    /// the same requests in order, waiting for `min_len` bytes whenever told to.
    #[test]
    fn pipelined_stream_in_random_chunks(
        reqs in prop::collection::vec(prop_oneof![
            args().prop_map(|a| (multibulk(&a), Some(a))),
            prop::collection::vec("[a-z]{1,6}", 1..5).prop_map(|w| {
                let line = format!("{}\r\n", w.join(" "));
                (line.into_bytes(), Some(w.into_iter().map(String::into_bytes).collect()))
            }),
            Just((b"*0\r\n".to_vec(), None)),
            Just((b"\r\n".to_vec(), None)),
        ], 1..12),
        cuts in prop::collection::vec(1usize..64, 1..64),
    ) {
        let stream: Vec<u8> = reqs.iter().flat_map(|(bytes, _)| bytes.clone()).collect();
        let mut s = scratch();
        let (mut buf, mut fed, mut seen, mut cut) = (Vec::new(), 0, Vec::new(), cuts.iter().cycle());
        let mut wait_for = 0;
        while fed < stream.len() || !buf.is_empty() {
            if buf.len() < wait_for || buf.is_empty() {
                prop_assert!(fed < stream.len(), "waiting for {wait_for} bytes past the stream's end");
                let n = (*cut.next().unwrap()).min(stream.len() - fed);
                buf.extend_from_slice(&stream[fed..fed + n]);
                fed += n;
                continue;
            }
            match run_with::<CAP>(&buf, &lim(), &mut s).unwrap() {
                Out::Command(a, n) => { seen.push(Some(a)); buf.drain(..n); wait_for = 0; }
                Out::Empty(n) => { seen.push(None); buf.drain(..n); wait_for = 0; }
                Out::Incomplete(m) => wait_for = m,
            }
        }
        let expected: Vec<_> = reqs.into_iter().map(|(_, a)| a).collect();
        prop_assert_eq!(seen, expected);
    }

    /// Growing prefixes parsed with one resume state give, call by call, what `parse` gives on that prefix (also after
    /// an outcome: the state starts over), under default and tight limits; and a receiver may always take something.
    #[test]
    fn resumed_parsing_equals_parsing_from_the_start(
        input in maybe_broken(),
        steps in prop::collection::vec(prop_oneof![1usize..4, 1usize..60], 1..40),
        tight in any::<bool>(),
    ) {
        let limits =
            if tight { Limits { max_bulk_len: 30, max_args: 8, max_inline: 8, max_frame: 150 } } else { lim() };
        let (mut s, mut resume) = (scratch(), Resume::default());
        let (mut k, mut step) = (0, steps.iter().cycle());
        loop {
            let got = run_resumed(&input[..k], &limits, &mut s, &mut resume);
            prop_assert_eq!(&got, &run_with::<CAP>(&input[..k], &limits, &mut s), "prefix {}", k);
            if let Ok(Out::Incomplete(min_len)) = got {
                prop_assert!(resume.take(&input[..k], &input[k..], min_len, &limits) > 0);
            }
            if k == input.len() {
                break;
            }
            k = (k + step.next().unwrap()).min(input.len());
        }
    }

    /// The receiver of the kernel's linearization: takes whatever has arrived, up to `Resume::take`, and parses at
    /// once; it sees what has arrived only up to its ring's end. It never takes a byte past the request (more requests
    /// are behind it), and sees the same requests.
    #[test]
    fn a_receiver_that_takes_what_it_may_never_passes_the_request(
        reqs in prop::collection::vec(prop_oneof![
            4 => args().prop_map(|a| (multibulk(&a), Some(a))),
            1 => Just((b"*0\r\n".to_vec(), None)),
            1 => Just((b"GET k\r\n".to_vec(), Some(vec![b"GET".to_vec(), b"k".to_vec()]))),
        ], 1..8),
        arrivals in prop::collection::vec(prop_oneof![1usize..4, 1usize..200], 1..64),
        ring in 16usize..300,
    ) {
        let stream: Vec<u8> = reqs.iter().flat_map(|(bytes, _)| bytes.clone()).collect();
        let (mut s, mut resume, mut arrival) = (scratch(), Resume::default(), arrivals.iter().cycle());
        let (mut arrived, mut start) = (0, 0);
        for (bytes, want) in &reqs {
            let mut have = 0;
            loop {
                let lin = &stream[start..start + have];
                match run_resumed(lin, &lim(), &mut s, &mut resume).unwrap() {
                    Out::Incomplete(min_len) => {
                        if arrived == start + have {
                            prop_assert!(arrived < stream.len(), "waiting past the stream's end");
                            arrived = (arrived + arrival.next().unwrap()).min(stream.len());
                        }
                        let at = start + have;
                        let front = &stream[at..arrived.min((at / ring + 1) * ring)];
                        let want = resume.take(lin, front, min_len, &lim());
                        prop_assert!(want > 0);
                        have += want.min(arrived - at);
                        prop_assert!(have <= bytes.len(), "took {} of a {}-byte request", have, bytes.len());
                    }
                    Out::Command(args, n) => {
                        prop_assert_eq!((Some(&args), n), (want.as_ref(), have));
                        break;
                    }
                    Out::Empty(n) => {
                        prop_assert_eq!((None, n), (want.as_ref(), have));
                        break;
                    }
                }
            }
            prop_assert_eq!(have, bytes.len());
            start += have;
        }
    }

    /// (3) Concatenated requests parse in sequence with exact `consumed` counts.
    #[test]
    fn pipelining_consumes_exactly_one_request(reqs in prop::collection::vec(args(), 1..8)) {
        let encoded: Vec<Vec<u8>> = reqs.iter().map(|a| multibulk(a)).collect();
        let stream = encoded.concat();
        let mut s = scratch();
        let mut pos = 0;
        for (a, e) in reqs.iter().zip(&encoded) {
            prop_assert_eq!(run_with::<CAP>(&stream[pos..], &lim(), &mut s), Ok(Out::Command(a.clone(), e.len())));
            pos += e.len();
        }
        prop_assert_eq!(run_with::<CAP>(&stream[pos..], &lim(), &mut s), Ok(Out::Incomplete(1)));
    }

    /// (4) Arbitrary bytes: no panic, progress or `Incomplete` (checked inside `run_with`), consistent prefixes.
    #[test]
    fn random_bytes_never_panic_and_prefixes_agree(input in prop::collection::vec(any::<u8>(), 0..200)) {
        let results = all_prefixes(&input, &lim(), &mut scratch());
        check_prefixes(&results)?;
    }

    /// (4) The same with protocol-shaped fragments, and tight limits so every limit path is hit.
    #[test]
    fn protocol_soup_never_panics_and_prefixes_agree(
        parts in prop::collection::vec(prop::sample::select(vec![
            "*", "$", "\r\n", "\r", "\n", "0", "1", "2", "3", "-1", "-", "+", " ", "\t", "\"", "'", "\\", "\\x4",
            "1", "a", "\0", "*2\r\n", "*1\r\n", "$1\r\na\r\n", "$0\r\n\r\n", "$3\r\n", "\x0b", "\u{ff}", "x",
        ]), 0..40),
        tight in any::<bool>(),
    ) {
        let input: Vec<u8> = parts.concat().into_bytes();
        let limits = if tight {
            Limits { max_bulk_len: 2, max_args: 3, max_inline: 8, max_frame: 24 }
        } else {
            lim()
        };
        let results = all_prefixes(&input, &limits, &mut scratch());
        check_prefixes(&results)?;
    }

    /// (6) Arguments quoted by the `sdssplitargs` rules parse back from an inline line.
    #[test]
    fn inline_quoting_round_trip(
        args in prop::collection::vec((arg(), any::<u8>(), any::<u64>()), 1..8),
        lead in "[ \t\x0b\x0c]{0,3}",
        trail in "[ \t\x0b\x0c\r]{0,3}",
        crlf in any::<bool>(),
    ) {
        let mut line = lead.into_bytes();
        for (i, (a, style, seed)) in args.iter().enumerate() {
            if i > 0 {
                line.push(if seed & 1 == 0 { b' ' } else { b'\t' });
                if seed & 2 != 0 {
                    line.extend_from_slice(b"\x0b\x0c ");
                }
            }
            quote(a, *style, *seed, &mut line);
        }
        if line.first() == Some(&b'*') {
            // A leading `*` makes it a multibulk request.
            line.insert(0, b' ');
        }
        if trail.starts_with(['\x0b', '\x0c']) {
            // Vertical tab and form feed do not end a bare token.
            line.push(b' ');
        }
        line.extend_from_slice(trail.as_bytes());
        line.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
        let expected: Vec<Vec<u8>> = args.into_iter().map(|(a, _, _)| a).collect();
        prop_assert_eq!(
            run_with::<CAP>(&line, &lim(), &mut scratch()),
            Ok(Out::Command(expected, line.len())),
            "{}", line.escape_ascii()
        );
    }

    /// (5) Every reply type decodes back, in RESP3 and in its RESP2 form.
    #[test]
    fn encoder_output_decodes_back(reply in reply()) {
        for proto in [Proto::Resp3, Proto::Resp2] {
            let mut buf = vec![0u8; 1 << 16];
            let mut e = Encoder::new(&mut buf, proto);
            let r = encode(&reply, &mut e);
            match expected(&reply, proto) {
                Some(v) => {
                    prop_assert_eq!(r, Ok(()));
                    prop_assert_eq!(decode_all(e.written()), v);
                }
                None => prop_assert_eq!(r, Err(EncodeError::NotInResp2)),
            }
        }
    }

    /// Encoding into a buffer of any size with a rollback on failure leaves the whole reply or nothing.
    #[test]
    fn encoding_is_all_or_nothing(reply in reply(), room in 0usize..256) {
        let mut big = vec![0u8; 1 << 16];
        let mut e = Encoder::new(&mut big, Proto::Resp3);
        encode(&reply, &mut e).unwrap();
        let full = e.written().to_vec();
        let mut buf = vec![0xA5u8; room];
        let mut e = Encoder::new(&mut buf, Proto::Resp3);
        let mark = e.mark();
        match encode(&reply, &mut e) {
            Ok(()) => prop_assert_eq!(e.written(), full.as_slice()),
            Err(EncodeError::NoRoom { needed }) => {
                prop_assert!(needed > e.remaining());
                prop_assert!(full.len() > room);
                e.rollback(mark);
                prop_assert!(e.is_empty());
            }
            Err(other) => prop_assert!(false, "{other:?}"),
        }
    }

    /// Double text: RESP3 grammar, and reads back as the same value (NaN as `nan`).
    #[test]
    fn doubles_read_back(bits in any::<u64>()) {
        let v = f64::from_bits(bits);
        let mut buf = [0; DOUBLE_MAX_LEN];
        let text = format_double(v, &mut buf);
        let Value::Double(t) = decode_all(&[b",", text, b"\r\n"].concat()) else { unreachable!() };
        let back: f64 = std::str::from_utf8(&t).unwrap().parse().unwrap();
        if v.is_nan() {
            prop_assert!(back.is_nan() && t == b"nan");
        } else {
            prop_assert_eq!(back.to_bits(), v.to_bits());
        }
    }
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Can be written without quotes.
fn bare_ok(a: &[u8]) -> bool {
    !a.is_empty() && a.iter().all(|&b| !is_space(b) && !matches!(b, b'"' | b'\'' | 0))
}

/// Appends `a` quoted by the `sdssplitargs` rules: bare, single- or double-quoted (by `style`), possibly with a bare
/// prefix and the quote starting mid-token; escapes chosen by `seed`.
fn quote(a: &[u8], style: u8, seed: u64, out: &mut Vec<u8>) {
    if style % 4 == 0 && bare_ok(a) {
        out.extend_from_slice(a);
        return;
    }
    // A bare prefix, then the quote mid-token.
    let split =
        if style % 3 == 0 { a.iter().position(|&b| !bare_ok(&[b])).unwrap_or(a.len()).min(a.len() / 2) } else { 0 };
    let (bare, rest) = a.split_at(split);
    out.extend_from_slice(bare);
    let single_ok = rest.iter().all(|&b| !matches!(b, b'\'' | b'\\' | b'\n' | 0));
    if style % 2 == 1 && single_ok {
        out.push(b'\'');
        out.extend_from_slice(rest);
        out.push(b'\'');
        return;
    }
    out.push(b'"');
    for (i, &b) in rest.iter().enumerate() {
        let r = seed.rotate_left(i as u32 * 7) & 3;
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(if r == 0 { b"\\x0a" } else { b"\\n" }),
            0 => out.extend_from_slice(b"\\x00"),
            b'\r' if r == 1 => out.extend_from_slice(b"\\r"),
            b'\t' if r == 1 => out.extend_from_slice(b"\\t"),
            0x08 if r != 0 => out.extend_from_slice(b"\\b"),
            0x07 if r != 0 => out.extend_from_slice(b"\\a"),
            _ if r == 2 => out.extend_from_slice(format!("\\x{b:02x}").as_bytes()),
            _ if r == 3 => out.extend_from_slice(format!("\\x{b:02X}").as_bytes()),
            // `\c` for an ordinary `c` is `c`.
            b'a'..=b'z' if r == 1 && !matches!(b, b'n' | b'r' | b't' | b'b' | b'a' | b'x') => {
                out.extend_from_slice(&[b'\\', b]);
            }
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

/// A reply tree to encode.
#[derive(Clone, Debug)]
enum Reply {
    Simple(Vec<u8>),
    Error(Vec<u8>),
    Int(i64),
    Bulk(Vec<u8>),
    Null,
    NullArray,
    Bool(bool),
    Double(f64),
    BigNumber(Vec<u8>),
    BulkError(Vec<u8>),
    Verbatim([u8; 3], Vec<u8>),
    Array(Vec<Reply>),
    Map(Vec<(Reply, Reply)>),
    Set(Vec<Reply>),
    Push(Vec<Reply>),
    Attribute(Vec<(Reply, Reply)>, Box<Reply>),
}

fn line_text() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>().prop_filter("no CR/LF", |b| *b != b'\r' && *b != b'\n'), 0..20)
}

fn reply() -> impl Strategy<Value = Reply> {
    let leaf = prop_oneof![
        line_text().prop_map(Reply::Simple),
        line_text().prop_map(Reply::Error),
        any::<i64>().prop_map(Reply::Int),
        prop::collection::vec(any::<u8>(), 0..30).prop_map(Reply::Bulk),
        Just(Reply::Null),
        Just(Reply::NullArray),
        any::<bool>().prop_map(Reply::Bool),
        any::<f64>().prop_map(Reply::Double),
        "-?[0-9]{1,40}".prop_map(|s| Reply::BigNumber(s.into_bytes())),
        line_text().prop_map(Reply::BulkError),
        ("[a-z]{3}", prop::collection::vec(any::<u8>(), 0..20))
            .prop_map(|(f, t)| Reply::Verbatim(f.as_bytes().try_into().unwrap(), t)),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Reply::Array),
            prop::collection::vec((inner.clone(), inner.clone()), 0..4).prop_map(Reply::Map),
            prop::collection::vec(inner.clone(), 0..6).prop_map(Reply::Set),
            prop::collection::vec(inner.clone(), 0..6).prop_map(Reply::Push),
            (prop::collection::vec((inner.clone(), inner.clone()), 1..3), inner)
                .prop_map(|(a, v)| Reply::Attribute(a, Box::new(v))),
        ]
    })
}

fn encode(r: &Reply, e: &mut Encoder<'_>) -> Result<(), EncodeError> {
    match r {
        Reply::Simple(t) => e.simple(t),
        Reply::Error(t) => e.error(t),
        Reply::Int(v) => e.integer(*v),
        Reply::Bulk(d) => e.bulk(d),
        Reply::Null => e.null(),
        Reply::NullArray => e.null_array(),
        Reply::Bool(b) => e.boolean(*b),
        Reply::Double(d) => e.double(*d),
        Reply::BigNumber(d) => e.big_number(d),
        Reply::BulkError(t) => e.bulk_error(t),
        Reply::Verbatim(f, t) => e.verbatim(f, t),
        Reply::Array(items) | Reply::Set(items) | Reply::Push(items) => {
            match r {
                Reply::Array(_) => e.array(items.len())?,
                Reply::Set(_) => e.set(items.len())?,
                _ => e.push(items.len())?,
            }
            items.iter().try_for_each(|i| encode(i, e))
        }
        Reply::Map(pairs) => {
            e.map(pairs.len())?;
            pairs.iter().try_for_each(|(k, v)| encode(k, e).and_then(|()| encode(v, e)))
        }
        Reply::Attribute(pairs, v) => {
            e.attribute(pairs.len())?;
            pairs.iter().try_for_each(|(k, v)| encode(k, e).and_then(|()| encode(v, e)))?;
            encode(v, e)
        }
    }
}

fn double_text(d: f64) -> Vec<u8> {
    let mut buf = [0; DOUBLE_MAX_LEN];
    format_double(d, &mut buf).to_vec()
}

/// What the decoder must see; `None` if the reply has no RESP2 form.
fn expected(r: &Reply, proto: Proto) -> Option<Value> {
    let v3 = proto == Proto::Resp3;
    let list = |items: &[Reply]| items.iter().map(|i| expected(i, proto)).collect::<Option<Vec<_>>>();
    let pairs = |p: &[(Reply, Reply)]| {
        p.iter().map(|(k, v)| Some((expected(k, proto)?, expected(v, proto)?))).collect::<Option<Vec<_>>>()
    };
    Some(match r {
        Reply::Simple(t) => Value::Simple(t.clone()),
        Reply::Error(t) => Value::Error(t.clone()),
        Reply::Int(v) => Value::Int(*v),
        Reply::Bulk(d) => Value::Bulk(d.clone()),
        Reply::Null if v3 => Value::Null,
        Reply::Null => Value::NullBulk,
        Reply::NullArray if v3 => Value::Null,
        Reply::NullArray => Value::NullArray,
        Reply::Bool(b) if v3 => Value::Bool(*b),
        Reply::Bool(b) => Value::Int(i64::from(*b)),
        Reply::Double(d) if v3 => Value::Double(double_text(*d)),
        Reply::Double(d) => Value::Bulk(double_text(*d)),
        Reply::BigNumber(d) if v3 => Value::BigNumber(d.clone()),
        Reply::BigNumber(d) => Value::Bulk(d.clone()),
        Reply::BulkError(t) if v3 => Value::BulkError(t.clone()),
        Reply::BulkError(t) => Value::Error(t.clone()),
        Reply::Verbatim(f, t) if v3 => Value::Verbatim(*f, t.clone()),
        Reply::Verbatim(_, t) => Value::Bulk(t.clone()),
        Reply::Array(items) => Value::Array(list(items)?),
        Reply::Set(items) if v3 => Value::Set(list(items)?),
        Reply::Push(items) if v3 => Value::Push(list(items)?),
        Reply::Set(items) | Reply::Push(items) => Value::Array(list(items)?),
        Reply::Map(p) if v3 => Value::Map(pairs(p)?),
        Reply::Map(p) => Value::Array(pairs(p)?.into_iter().flat_map(|(k, v)| [k, v]).collect()),
        Reply::Attribute(p, v) if v3 => Value::Attribute(pairs(p)?, Box::new(expected(v, proto)?)),
        Reply::Attribute(..) => return None,
    })
}
