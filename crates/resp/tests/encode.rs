//! Reply encoder unit tests: exact bytes of every type in RESP3 and its RESP2 form, invalid text, all-or-nothing
//! writes and rollback.

mod common;

use common::{Value, decode_all};
use resp::{EncodeError, Encoder, Proto};

/// Runs `f` on a fresh encoder with a roomy buffer and returns what it wrote.
fn enc(proto: Proto, f: impl FnOnce(&mut Encoder<'_>) -> Result<(), EncodeError>) -> Vec<u8> {
    let mut buf = vec![0u8; 4096];
    let mut e = Encoder::new(&mut buf, proto);
    f(&mut e).unwrap();
    e.written().to_vec()
}

fn both(f: impl Fn(&mut Encoder<'_>) -> Result<(), EncodeError>) -> (Vec<u8>, Vec<u8>) {
    (enc(Proto::Resp3, &f), enc(Proto::Resp2, &f))
}

type EncodeFn = dyn Fn(&mut Encoder<'_>) -> Result<(), EncodeError>;

#[test]
fn every_type_in_both_versions() {
    let cases: Vec<(Box<EncodeFn>, &[u8], &[u8])> = vec![
        (Box::new(|e| e.simple(b"OK")), b"+OK\r\n", b"+OK\r\n"),
        (Box::new(|e| e.simple(b"")), b"+\r\n", b"+\r\n"),
        (Box::new(|e| e.error(b"ERR bad")), b"-ERR bad\r\n", b"-ERR bad\r\n"),
        (Box::new(|e| e.integer(0)), b":0\r\n", b":0\r\n"),
        (Box::new(|e| e.integer(-42)), b":-42\r\n", b":-42\r\n"),
        (Box::new(|e| e.integer(i64::MAX)), b":9223372036854775807\r\n", b":9223372036854775807\r\n"),
        (Box::new(|e| e.integer(i64::MIN)), b":-9223372036854775808\r\n", b":-9223372036854775808\r\n"),
        (Box::new(|e| e.bulk(b"hello")), b"$5\r\nhello\r\n", b"$5\r\nhello\r\n"),
        (Box::new(|e| e.bulk(b"")), b"$0\r\n\r\n", b"$0\r\n\r\n"),
        (Box::new(|e| e.bulk(b"a\r\nb\0")), b"$5\r\na\r\nb\0\r\n", b"$5\r\na\r\nb\0\r\n"),
        (Box::new(|e| e.null()), b"_\r\n", b"$-1\r\n"),
        (Box::new(|e| e.null_array()), b"_\r\n", b"*-1\r\n"),
        (Box::new(|e| e.array(3)), b"*3\r\n", b"*3\r\n"),
        (Box::new(|e| e.array(0)), b"*0\r\n", b"*0\r\n"),
        (Box::new(|e| e.boolean(true)), b"#t\r\n", b":1\r\n"),
        (Box::new(|e| e.boolean(false)), b"#f\r\n", b":0\r\n"),
        (Box::new(|e| e.double(1.5)), b",1.5\r\n", b"$3\r\n1.5\r\n"),
        (Box::new(|e| e.double(1.0)), b",1\r\n", b"$1\r\n1\r\n"),
        (Box::new(|e| e.double(-0.0)), b",-0\r\n", b"$2\r\n-0\r\n"),
        (Box::new(|e| e.double(f64::INFINITY)), b",inf\r\n", b"$3\r\ninf\r\n"),
        (Box::new(|e| e.double(f64::NEG_INFINITY)), b",-inf\r\n", b"$4\r\n-inf\r\n"),
        (Box::new(|e| e.double(-f64::NAN)), b",nan\r\n", b"$3\r\nnan\r\n"),
        (
            Box::new(|e| e.big_number(b"-123456789012345678901234567890")),
            b"(-123456789012345678901234567890\r\n",
            b"$31\r\n-123456789012345678901234567890\r\n",
        ),
        (Box::new(|e| e.bulk_error(b"SYNTAX bad")), b"!10\r\nSYNTAX bad\r\n", b"-SYNTAX bad\r\n"),
        (Box::new(|e| e.verbatim(b"txt", b"Some")), b"=8\r\ntxt:Some\r\n", b"$4\r\nSome\r\n"),
        (Box::new(|e| e.verbatim(b"mkd", b"")), b"=4\r\nmkd:\r\n", b"$0\r\n\r\n"),
        (Box::new(|e| e.map(2)), b"%2\r\n", b"*4\r\n"),
        (Box::new(|e| e.set(5)), b"~5\r\n", b"*5\r\n"),
        (Box::new(|e| e.push(3)), b">3\r\n", b"*3\r\n"),
    ];
    for (f, v3, v2) in &cases {
        let (got3, got2) = both(f);
        assert_eq!(got3.escape_ascii().to_string(), v3.escape_ascii().to_string());
        assert_eq!(got2.escape_ascii().to_string(), v2.escape_ascii().to_string());
    }
    assert_eq!(enc(Proto::Resp3, |e| e.attribute(1)), b"|1\r\n");
}

#[test]
fn attributes_have_no_resp2_form() {
    let mut buf = [0u8; 16];
    let mut e = Encoder::new(&mut buf, Proto::Resp2);
    assert_eq!(e.attribute(1), Err(EncodeError::NotInResp2));
    assert!(e.is_empty());
    assert_eq!(e.proto(), Proto::Resp2);
}

#[test]
fn line_types_reject_cr_and_lf() {
    for proto in [Proto::Resp2, Proto::Resp3] {
        let mut buf = [0u8; 64];
        let mut e = Encoder::new(&mut buf, proto);
        for text in [&b"a\rb"[..], b"a\nb", b"\r\n", b"x\r"] {
            assert_eq!(e.simple(text), Err(EncodeError::InvalidText));
            assert_eq!(e.error(text), Err(EncodeError::InvalidText));
        }
        for digits in [&b""[..], b"-", b"+1", b"1.0", b"1 ", b"--1", b"1\r\n"] {
            assert_eq!(e.big_number(digits), Err(EncodeError::InvalidText), "{digits:?}");
        }
        assert!(e.is_empty());
    }
    // A bulk error may hold CR/LF in RESP3 (binary-safe), not as RESP2's simple error.
    assert_eq!(enc(Proto::Resp3, |e| e.bulk_error(b"a\r\nb")), b"!4\r\na\r\nb\r\n");
    let mut buf = [0u8; 64];
    assert_eq!(Encoder::new(&mut buf, Proto::Resp2).bulk_error(b"a\r\nb"), Err(EncodeError::InvalidText));
}

#[test]
fn no_room_writes_nothing_and_reports_the_element_size() {
    type F = fn(&mut Encoder<'_>) -> Result<(), EncodeError>;
    let fs: [F; 10] = [
        |e| e.simple(b"OK"),
        |e| e.integer(-1234),
        |e| e.bulk(b"value"),
        |e| e.null(),
        |e| e.array(12),
        |e| e.double(0.1),
        |e| e.verbatim(b"txt", b"abc"),
        |e| e.big_number(b"123"),
        |e| e.map(7),
        |e| e.boolean(true),
    ];
    for proto in [Proto::Resp2, Proto::Resp3] {
        for f in fs {
            let full = enc(proto, f);
            for room in 0..full.len() {
                // A prefix already in the buffer stays intact.
                let mut buf = vec![0xAAu8; 4 + room];
                let mut e = Encoder::new(&mut buf, proto);
                e.simple(b"X").unwrap();
                assert_eq!(f(&mut e), Err(EncodeError::NoRoom { needed: full.len() }));
                assert_eq!(e.written(), b"+X\r\n");
                assert!(buf[4..].iter().all(|&b| b == 0xAA), "garbage after a refused write");
            }
            let mut buf = vec![0u8; full.len()];
            let mut e = Encoder::new(&mut buf, proto);
            f(&mut e).unwrap();
            assert_eq!((e.written(), e.remaining()), (full.as_slice(), 0));
        }
    }
}

#[test]
fn a_bulk_string_streamed_in_chunks_decodes_as_one() {
    // 1 MiB payload into a 16 KiB buffer, drained between chunks (as a socket would).
    let payload: Vec<u8> = (0..1u32 << 20).map(|i| (i * 7 + i / 251) as u8).collect();
    let mut wire = Vec::new();
    let mut buf = [0u8; 16 << 10];
    let mut e = Encoder::new(&mut buf, Proto::Resp2);
    e.bulk_header(payload.len()).unwrap();
    let mut rest = payload.as_slice();
    while !rest.is_empty() {
        let room = e.remaining();
        if room == 0 {
            wire.extend_from_slice(e.written());
            e = Encoder::new(&mut buf, Proto::Resp2);
            continue;
        }
        let (chunk, tail) = rest.split_at(room.min(rest.len()).min(5000));
        e.raw(chunk).unwrap();
        rest = tail;
    }
    if e.bulk_end().is_err() {
        wire.extend_from_slice(e.written());
        e = Encoder::new(&mut buf, Proto::Resp2);
        e.bulk_end().unwrap();
    }
    wire.extend_from_slice(e.written());
    assert_eq!(decode_all(&wire), Value::Bulk(payload));
    // Same bytes as the one-shot bulk; the header alone is all or nothing too.
    assert_eq!(enc(Proto::Resp3, |e| e.bulk_header(5)), b"$5\r\n");
    let mut small = [0u8; 3];
    let mut e = Encoder::new(&mut small, Proto::Resp3);
    assert_eq!(e.bulk_header(10), Err(EncodeError::NoRoom { needed: 5 }));
    assert_eq!(e.raw(b"abcd"), Err(EncodeError::NoRoom { needed: 4 }));
    assert!(e.is_empty());
}

#[test]
fn verbatim_formats_are_three_plain_bytes() {
    for proto in [Proto::Resp2, Proto::Resp3] {
        let mut buf = [0u8; 64];
        let mut e = Encoder::new(&mut buf, proto);
        for format in [&b""[..], b"tx", b"txtt", b"t:t", b"tx\r", b"\ntx", b":::"] {
            assert_eq!(e.verbatim(format, b"x"), Err(EncodeError::InvalidText), "{format:?}");
        }
        assert!(e.is_empty());
    }
}

#[test]
fn oversized_counts_overflow_instead_of_panicking() {
    let mut buf = [0u8; 64];
    let mut e = Encoder::new(&mut buf, Proto::Resp2);
    assert_eq!(e.map(usize::MAX / 2 + 1), Err(EncodeError::Overflow));
    assert!(e.is_empty());
    e.map(usize::MAX / 2).unwrap();
    assert_eq!(e.written(), format!("*{}\r\n", usize::MAX - 1).as_bytes());
    let mut e = Encoder::new(&mut buf, Proto::Resp3);
    e.map(usize::MAX).unwrap();
    e.array(usize::MAX).unwrap();
    assert_eq!(e.written(), format!("%{0}\r\n*{0}\r\n", usize::MAX).as_bytes());
    assert_eq!(EncodeError::Overflow.to_string(), "reply element size overflows");
}

#[test]
fn rollback_undoes_a_partial_aggregate() {
    let mut buf = [0u8; 24];
    let mut e = Encoder::new(&mut buf, Proto::Resp3);
    e.simple(b"OK").unwrap();
    let mark = e.mark();
    e.array(2).unwrap();
    e.bulk(b"first").unwrap();
    assert!(matches!(e.bulk(b"second, too long"), Err(EncodeError::NoRoom { .. })));
    e.rollback(mark);
    assert_eq!(e.written(), b"+OK\r\n");
    e.error(b"ERR full").unwrap();
    assert_eq!(e.written(), b"+OK\r\n-ERR full\r\n");
    // A mark past the end does nothing.
    let later = e.mark();
    e.rollback(mark);
    e.rollback(later);
    assert_eq!(e.written(), b"+OK\r\n");
}

#[test]
fn a_nested_reply_decodes_back() {
    let out = enc(Proto::Resp3, |e| {
        e.attribute(1)?;
        e.simple(b"ttl")?;
        e.integer(3)?;
        e.map(2)?;
        e.bulk(b"k")?;
        e.set(2)?;
        e.boolean(true)?;
        e.null()?;
        e.verbatim(b"txt", b"v")?;
        e.push(1)?;
        e.double(2.5)
    });
    assert_eq!(
        decode_all(&out),
        Value::Attribute(
            vec![(Value::Simple(b"ttl".to_vec()), Value::Int(3))],
            Box::new(Value::Map(vec![
                (Value::Bulk(b"k".to_vec()), Value::Set(vec![Value::Bool(true), Value::Null])),
                (Value::Verbatim(*b"txt", b"v".to_vec()), Value::Push(vec![Value::Double(b"2.5".to_vec())])),
            ]))
        )
    );
}
