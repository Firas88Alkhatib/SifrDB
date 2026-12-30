//! Request parser unit tests: every multibulk and inline grammar rule, every error with its exact text, every limit.

mod common;

use common::{CAP, Out, cmd, err, err_with, lim, multibulk, run, run_resumed, run_with, v};
use resp::{Arg, Limits, Parsed, ProtoError, Resume, parse};

// ---- Multibulk ----

#[test]
fn multibulk_commands_parse_to_slices_of_the_input() {
    let input = b"*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n$5\r\nvalue\r\n";
    let mut scratch = [0u8; 0];
    let mut argv = [Arg::default(); 4];
    let Ok(Parsed::Command { argc, consumed }) = parse(input, &lim(), &mut scratch, &mut argv) else { panic!() };
    assert_eq!((argc, consumed), (3, input.len()));
    // Zero-copy: every argument is a range of the input.
    assert_eq!(argv[..3].iter().map(|a| a.range()).collect::<Vec<_>>(), [8..11, 17..20, 26..31]);
    assert!(argv[..3].iter().all(|a| !a.in_scratch()));
    assert_eq!(argv[2].get(input, &scratch), b"value");
    // The slot after them is untouched; a range outside the buffers gives an empty slice.
    assert_eq!(argv[3], Arg::default());
    assert_eq!(argv[2].get(b"short", &[]), b"");
}

#[test]
fn the_argument_array_is_reused_across_requests() {
    let mut scratch = [0u8; 16];
    let mut argv = [Arg::default(); 4];
    let mut seen = Vec::new();
    for input in [&b"*1\r\n$1\r\na\r\n"[..], b"\"x\\ny\" b\n", b"*2\r\n$1\r\nc\r\n$0\r\n\r\n"] {
        let Ok(Parsed::Command { argc, .. }) = parse(input, &lim(), &mut scratch, &mut argv) else { panic!() };
        seen.push(argv[..argc].iter().map(|a| a.get(input, &scratch).to_vec()).collect::<Vec<_>>());
    }
    assert_eq!(seen, [v(&[b"a"]), v(&[b"x\ny", b"b"]), v(&[b"c", b""])]);
}

#[test]
fn parse_returns_a_small_value_whatever_the_argument_capacity() {
    // The arguments live in the caller's array: the result is three words, so a 1024-argument parse costs no
    // memset and no large stack frame (the kernel's frame budget is 16 KiB). An argument is two words.
    assert_eq!(size_of::<Arg>(), 2 * size_of::<usize>());
    assert!(size_of::<Result<Parsed, ProtoError>>() <= 3 * size_of::<usize>());
    assert!(size_of::<Parsed>() <= 3 * size_of::<usize>());
    let mut argv = vec![Arg::default(); 1024];
    let args: Vec<Vec<u8>> = (0..1024).map(|i| format!("k{i}").into_bytes()).collect();
    let input = common::multibulk(&args);
    let r = parse(&input, &lim(), &mut [], &mut argv);
    assert_eq!(r, Ok(Parsed::Command { argc: 1024, consumed: input.len() }));
    assert!(argv.iter().zip(&args).all(|(a, b)| a.get(&input, &[]) == b.as_slice()));
    let input = common::multibulk(&vec![b"x".to_vec(); 1025]);
    assert_eq!(parse(&input, &lim(), &mut [], &mut argv), Err(ProtoError::TooManyArgs));
}

#[test]
fn bulk_data_is_binary_safe() {
    let data = b"a\r\nb\0c\rd\ne\xff*$";
    let mut input = format!("*2\r\n$4\r\nECHO\r\n${}\r\n", data.len()).into_bytes();
    input.extend_from_slice(data);
    input.extend_from_slice(b"\r\n");
    assert_eq!(cmd(&input), v(&[b"ECHO", data]));
}

#[test]
fn empty_bulk_is_an_empty_argument() {
    assert_eq!(cmd(b"*2\r\n$0\r\n\r\n$1\r\nx\r\n"), v(&[b"", b"x"]));
    assert_eq!(cmd(b"*1\r\n$0\r\n\r\n"), v(&[b""]));
}

#[test]
fn zero_and_negative_counts_are_empty_requests() {
    for input in [&b"*0\r\n"[..], b"*-1\r\n", b"*-5\r\n", b"*-9223372036854775808\r\n"] {
        assert_eq!(run(input, &lim()), Ok(Out::Empty(input.len())), "{input:?}");
    }
    // The next request follows right after.
    assert_eq!(run(b"*0\r\n*1\r\n$1\r\na\r\n", &lim()), Ok(Out::Empty(4)));
}

#[test]
fn counts_and_lengths_must_be_canonical() {
    for bad in ["+5", "05", "00", "-0", "", "-", " 1", "1 ", "1x", "0x1", "1.0", "--1"] {
        let input = format!("*{bad}\r\n");
        assert_eq!(err(input.as_bytes()), ProtoError::InvalidMultibulkLength, "{input:?}");
        let input = format!("*1\r\n${bad}\r\n");
        assert_eq!(err(input.as_bytes()), ProtoError::InvalidBulkLength, "{input:?}");
    }
}

#[test]
fn huge_counts_and_lengths_are_rejected_without_overflow() {
    for count in ["2147483648", "9223372036854775807", "9223372036854775808", "99999999999999999999999"] {
        assert_eq!(err(format!("*{count}\r\n").as_bytes()), ProtoError::InvalidMultibulkLength, "{count}");
    }
    // i32::MAX is a valid count, but more than the array holds.
    assert_eq!(err(b"*2147483647\r\n"), ProtoError::TooManyArgs);
    for len in ["9223372036854775807", "9223372036854775808", "18446744073709551615", "-1", "-9223372036854775808"] {
        assert_eq!(err(format!("*1\r\n${len}\r\n").as_bytes()), ProtoError::InvalidBulkLength, "{len}");
    }
    // Limits that admit everything still cannot overflow the frame arithmetic.
    let open = Limits { max_bulk_len: usize::MAX, max_args: usize::MAX, max_inline: 1 << 16, max_frame: usize::MAX };
    let r = run(b"*1\r\n$9223372036854775807\r\n", &open);
    // On 64-bit hosts 2^63 - 1 + 11 fits a usize: the parser asks for the whole frame.
    assert_eq!(r, Ok(Out::Incomplete(9223372036854775807 + 26 + 2)));
}

#[test]
fn null_bulk_in_a_request_is_invalid() {
    assert_eq!(err(b"*1\r\n$-1\r\n"), ProtoError::InvalidBulkLength);
}

#[test]
fn elements_must_be_bulk_strings() {
    assert_eq!(err(b"*1\r\n:1\r\n"), ProtoError::ExpectedDollar(b':'));
    assert_eq!(err(b"*1\r\n+OK\r\n"), ProtoError::ExpectedDollar(b'+'));
    assert_eq!(err(b"*1\r\n*1\r\n"), ProtoError::ExpectedDollar(b'*'));
    assert_eq!(err(b"*1\r\n\r\n"), ProtoError::ExpectedDollar(b'\r'));
    // RESP3 streamed strings are not accepted.
    assert_eq!(err(b"*1\r\n$?\r\n"), ProtoError::InvalidBulkLength);
    assert_eq!(err(b"*?\r\n"), ProtoError::InvalidMultibulkLength);
    // The second element is checked too.
    assert_eq!(err(b"*2\r\n$1\r\na\r\nx1\r\n"), ProtoError::ExpectedDollar(b'x'));
}

#[test]
fn line_ends_must_be_crlf() {
    assert_eq!(err(b"*1\rx"), ProtoError::ExpectedCrlf);
    assert_eq!(err(b"*1\r\n$1\rx"), ProtoError::ExpectedCrlf);
    // Bulk data must be followed by exactly CRLF.
    assert_eq!(err(b"*1\r\n$1\r\nab\r\n"), ProtoError::ExpectedCrlf);
    assert_eq!(err(b"*1\r\n$1\r\na\n\r"), ProtoError::ExpectedCrlf);
    assert_eq!(err(b"*1\r\n$1\r\na\rx"), ProtoError::ExpectedCrlf);
    assert_eq!(err(b"*1\r\n$1\r\naxx"), ProtoError::ExpectedCrlf);
    // A bare LF in a header is not a line end: the line runs on to the next CR, Redis-style.
    assert_eq!(err(b"*1\n$1\r\na\r\n"), ProtoError::InvalidMultibulkLength);
}

#[test]
fn incomplete_requests_consume_nothing_and_say_how_much_they_need() {
    let full = b"*2\r\n$3\r\nGET\r\n$3\r\nkey\r\n";
    let cases: &[(&[u8], usize)] = &[
        (b"", 1),
        (b"*", 2),
        (b"*2", 3),
        (b"*2\r", 4),          // CR at the very end: waits for the LF
        (b"*2\r\n", 5),        // header done, element line not started
        (b"*2\r\n$3\r", 8),    // element header CR at the end
        (b"*2\r\n$3\r\n", 13), // bulk length known: the whole element
        (b"*2\r\n$3\r\nGE", 13),
        (b"*2\r\n$3\r\nGET", 13),
        (b"*2\r\n$3\r\nGET\r", 13),
        (b"*2\r\n$3\r\nGET\r\n$3\r\nkey\r", full.len()),
    ];
    for &(prefix, min_len) in cases {
        assert_eq!(run(prefix, &lim()), Ok(Out::Incomplete(min_len)), "{:?}", prefix.escape_ascii().to_string());
    }
    // A big bulk string announces the whole frame at once.
    assert_eq!(run(b"*1\r\n$1000000\r\nabc", &lim()), Ok(Out::Incomplete(4 + 10 + 1_000_000 + 2)));
}

#[test]
fn pipelined_requests_parse_one_at_a_time() {
    let mut stream = Vec::new();
    stream.extend_from_slice(b"*1\r\n$4\r\nPING\r\n");
    stream.extend_from_slice(b"*0\r\n");
    stream.extend_from_slice(b"PING\r\n");
    stream.extend_from_slice(b"\r\n");
    stream.extend_from_slice(b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n");
    stream.extend_from_slice(b"*1\r\n$4\r\nPI");
    let mut pos = 0;
    let mut seen = Vec::new();
    loop {
        match run(&stream[pos..], &lim()).unwrap() {
            Out::Command(args, n) => {
                seen.push(Some(args));
                pos += n;
            }
            Out::Empty(n) => {
                seen.push(None);
                pos += n;
            }
            Out::Incomplete(min) => {
                assert_eq!(min, 14);
                break;
            }
        }
    }
    assert_eq!(seen, vec![Some(v(&[b"PING"])), None, Some(v(&[b"PING"])), None, Some(v(&[b"GET", b"k"]))]);
    assert_eq!(&stream[pos..], b"*1\r\n$4\r\nPI");
}

// ---- Limits ----

#[test]
fn header_lines_without_cr_within_the_inline_limit_are_too_big() {
    let l = Limits { max_inline: 8, ..lim() };
    // `*` + 7 digits: the CR is not among the first 8 bytes.
    assert_eq!(err_with(b"*1234567", &l), ProtoError::TooBigMbulkCount);
    assert_eq!(run(b"*123456", &l), Ok(Out::Incomplete(8)));
    // The CR is the 8th byte: within the limit (then not canonical); the 9th: too big.
    assert_eq!(run(b"*000001\r\n", &l), Err(ProtoError::InvalidMultibulkLength));
    assert_eq!(run(b"*0000001\r\n", &l), Err(ProtoError::TooBigMbulkCount));
    assert_eq!(run(b"*1\r\n$0000001", &l), Err(ProtoError::TooBigBulkCount));
    assert_eq!(run(b"*1\r\n$000000", &l), Ok(Out::Incomplete(12)));
    // Short canonical lines too (the parser's fast path honours the limit).
    let l = Limits { max_inline: 3, ..lim() };
    assert_eq!(run(b"*1\r\n$1\r\na\r\n", &l).unwrap(), Out::Command(v(&[b"a"]), 11));
    assert_eq!(err_with(b"*12\r\n", &l), ProtoError::TooBigMbulkCount);
    assert_eq!(err_with(b"*1\r\n$12\r\n", &l), ProtoError::TooBigBulkCount);
    // 18 and 19 digits (the fast path stops at 18).
    let l = Limits { max_args: usize::MAX, ..lim() };
    assert_eq!(err_with(b"*999999999999999999\r\n", &l), ProtoError::InvalidMultibulkLength);
    assert_eq!(err_with(b"*1\r\n$999999999999999999\r\n", &l), ProtoError::InvalidBulkLength);
    assert_eq!(err_with(b"*1\r\n$1000000000000000000\r\n", &l), ProtoError::InvalidBulkLength);
    // Default: 64 KiB.
    let long = vec![b'1'; Limits::INLINE_MAX];
    assert_eq!(err(&[b"*".as_slice(), &long].concat()), ProtoError::TooBigMbulkCount);
    assert_eq!(err(&[b"*1\r\n$".as_slice(), &long].concat()), ProtoError::TooBigBulkCount);
    assert_eq!(run(&[b"*".as_slice(), &long[2..]].concat(), &lim()), Ok(Out::Incomplete(Limits::INLINE_MAX)));
}

#[test]
fn bulk_length_limit() {
    let l = Limits { max_bulk_len: 4, ..lim() };
    assert_eq!(run(b"*1\r\n$4\r\nabcd\r\n", &l).unwrap(), Out::Command(v(&[b"abcd"]), 14));
    assert_eq!(err_with(b"*1\r\n$5\r\n", &l), ProtoError::InvalidBulkLength);
    let l = Limits { max_bulk_len: 0, ..lim() };
    assert_eq!(run(b"*1\r\n$0\r\n\r\n", &l).unwrap(), Out::Command(v(&[b""]), 10));
    assert_eq!(err_with(b"*1\r\n$1\r\n", &l), ProtoError::InvalidBulkLength);
}

#[test]
fn argument_limit_and_capacity() {
    let l = Limits { max_args: 2, ..lim() };
    assert_eq!(run(b"*2\r\n$1\r\na\r\n$1\r\nb\r\n", &l).unwrap(), Out::Command(v(&[b"a", b"b"]), 18));
    // Checked on the announced count, before any element arrived.
    assert_eq!(err_with(b"*3\r\n", &l), ProtoError::TooManyArgs);
    assert_eq!(err_with(b"a b c\n", &l), ProtoError::TooManyArgs);
    assert_eq!(run(b"a b\n", &l).unwrap(), Out::Command(v(&[b"a", b"b"]), 4));
    // The array's capacity caps it too.
    let mut scratch = [0u8; 64];
    assert_eq!(run_with::<2>(b"*3\r\n", &lim(), &mut scratch), Err(ProtoError::TooManyArgs));
    assert_eq!(run_with::<2>(b"a b c\n", &lim(), &mut scratch), Err(ProtoError::TooManyArgs));
    assert_eq!(run_with::<2>(b"a b\n", &lim(), &mut scratch).unwrap(), Out::Command(v(&[b"a", b"b"]), 4));
    assert_eq!(run_with::<0>(b"*1\r\n", &lim(), &mut scratch), Err(ProtoError::TooManyArgs));
    assert_eq!(run_with::<0>(b"*0\r\n", &lim(), &mut scratch), Ok(Out::Empty(4)));
    assert_eq!(run_with::<0>(b" \n", &lim(), &mut scratch), Ok(Out::Empty(2)));
    // CAP arguments fit exactly.
    let args: Vec<Vec<u8>> = (0..CAP).map(|i| vec![b'a' + (i % 26) as u8]).collect();
    assert_eq!(cmd(&common::multibulk(&args)), args);
}

#[test]
fn frame_limit_is_checked_on_announced_lengths() {
    let req = b"*2\r\n$3\r\nGET\r\n$3\r\nkey\r\n";
    let l = Limits { max_frame: req.len(), ..lim() };
    assert_eq!(run(req, &l).unwrap(), Out::Command(v(&[b"GET", b"key"]), req.len()));
    let l = Limits { max_frame: req.len() - 1, ..lim() };
    // Rejected as soon as the second `$3` line is in, before its data.
    assert_eq!(err_with(&req[..17], &l), ProtoError::FrameTooBig);
    assert_eq!(run(&req[..16], &l), Ok(Out::Incomplete(17)));
    // A 1 MiB bulk string under a 64 KiB frame limit: refused at its header.
    let l = Limits { max_frame: 64 << 10, ..lim() };
    assert_eq!(err_with(b"*1\r\n$1048576\r\n", &l), ProtoError::FrameTooBig);
    // The count line alone.
    let l = Limits { max_frame: 3, ..lim() };
    assert_eq!(err_with(b"*0\r\n", &l), ProtoError::FrameTooBig);
    // Inline lines too.
    let l = Limits { max_frame: 4, ..lim() };
    assert_eq!(run(b"abc\n", &l).unwrap(), Out::Command(v(&[b"abc"]), 4));
    assert_eq!(err_with(b"abcd\n", &l), ProtoError::FrameTooBig);
}

#[test]
fn zero_limits_do_not_panic() {
    let l = Limits { max_bulk_len: 0, max_args: 0, max_inline: 0, max_frame: 0 };
    assert_eq!(run(b"", &l), Ok(Out::Incomplete(1)));
    assert_eq!(err_with(b"*", &l), ProtoError::TooBigMbulkCount);
    assert_eq!(err_with(b"x", &l), ProtoError::TooBigInline);
}

// ---- Inline ----

#[test]
fn inline_commands_split_on_whitespace() {
    assert_eq!(cmd(b"PING\r\n"), v(&[b"PING"]));
    assert_eq!(cmd(b"PING\n"), v(&[b"PING"]));
    assert_eq!(cmd(b"SET key value\r\n"), v(&[b"SET", b"key", b"value"]));
    assert_eq!(cmd(b"  SET \t key \x0b\x0cvalue  \r\n"), v(&[b"SET", b"key", b"value"]));
    // Unquoted tokens end only at space, tab, CR, LF: vertical tab and form feed stay inside a token.
    assert_eq!(cmd(b"a\x0bb c\x0c\n"), v(&[b"a\x0bb", b"c\x0c"]));
    // Only the last CR before the LF is stripped; an inner CR separates tokens.
    assert_eq!(cmd(b"a\rb\r\n"), v(&[b"a", b"b"]));
    assert_eq!(cmd(b"a\r\r\n"), v(&[b"a"]));
    // Bytes above 0x7f are ordinary.
    assert_eq!(cmd(b"\xff\xfe x\n"), v(&[b"\xff\xfe", b"x"]));
}

#[test]
fn unquoted_and_plain_quoted_inline_arguments_are_zero_copy() {
    let input = b"GET \"a key\" 'b' \"\"\r\n";
    let mut scratch = [0u8; 0];
    let mut argv = [Arg::default(); 4];
    let Ok(Parsed::Command { argc, consumed }) = parse(input, &lim(), &mut scratch, &mut argv) else { panic!() };
    assert_eq!((argc, consumed), (4, input.len()));
    assert!(argv.iter().all(|a| !a.in_scratch()));
    let got: Vec<&[u8]> = argv.iter().map(|a| a.get(input, &scratch)).collect();
    assert_eq!(got, [&b"GET"[..], b"a key", b"b", b""]);
    // An escaped argument is unescaped into scratch.
    let mut scratch = [0u8; 8];
    let input = b"a \"b\\tc\"\n";
    assert_eq!(parse(input, &lim(), &mut scratch, &mut argv), Ok(Parsed::Command { argc: 2, consumed: 9 }));
    assert_eq!((argv[0].in_scratch(), argv[1].in_scratch(), argv[1].range()), (false, true, 0..3));
    assert_eq!(argv[1].get(input, &scratch), b"b\tc");
}

#[test]
fn empty_and_blank_inline_lines_are_empty_requests() {
    for input in [&b"\n"[..], b"\r\n", b"   \r\n", b"\t\x0b\x0c\n", b" \r \r\n"] {
        assert_eq!(run(input, &lim()), Ok(Out::Empty(input.len())), "{input:?}");
    }
}

#[test]
fn double_quotes_and_escapes() {
    assert_eq!(cmd(b"SET \"a b\" \"\"\n"), v(&[b"SET", b"a b", b""]));
    let input = [&br#""\n\r\t\b\a\"\\\q\x41\x6a\xFf""#[..], b"\n"].concat();
    assert_eq!(cmd(&input), v(&[b"\n\r\t\x08\x07\"\\qAj\xff"]));
    // `\x` without two hex digits is `x` followed by the rest.
    assert_eq!(cmd(b"\"\\xZZ\" \"\\x4\" \"\\x\"\n"), v(&[b"xZZ", b"x4", b"x"]));
    // Spaces, single quotes and CR inside double quotes are kept.
    assert_eq!(cmd(b"\"a 'b'\tc\rd\"\n"), v(&[b"a 'b'\tc\rd"]));
}

#[test]
fn single_quotes_only_escape_the_quote() {
    assert_eq!(cmd(b"'a b' 'it\\'s' '\\n\\x41\\ '\n"), v(&[b"a b", b"it's", b"\\n\\x41\\ "]));
    assert_eq!(cmd(b"'\"'\n"), v(&[b"\""]));
}

#[test]
fn quotes_may_start_mid_token() {
    assert_eq!(cmd(b"a\"b c\"\n"), v(&[b"ab c"]));
    assert_eq!(cmd(b"key'x y' z\n"), v(&[b"keyx y", b"z"]));
    assert_eq!(cmd(b"a\"\"\n"), v(&[b"a"]));
    assert_eq!(cmd(b"a\"\\x41\" b\n"), v(&[b"aA", b"b"]));
}

#[test]
fn closing_quote_must_be_followed_by_whitespace_or_the_end() {
    for input in [&b"\"a\"b\n"[..], b"'a'b\n", b"\"a\"\"b\"\n", b"x \"a\"'b'\n", b"a\"b\"c\n"] {
        assert_eq!(err(input), ProtoError::UnbalancedQuotes, "{input:?}");
    }
    assert_eq!(cmd(b"\"a\"\tb\n"), v(&[b"a", b"b"]));
    assert_eq!(cmd(b"\"a\"\x0bb\n"), v(&[b"a", b"b"]));
    assert_eq!(cmd(b"\"a\"\r\n"), v(&[b"a"]));
}

#[test]
fn unterminated_quotes_are_unbalanced() {
    for input in [&b"\"abc\n"[..], b"'abc\n", b"a \"\n", b"\"\\\"\n", b"'\\'\n", b"\"a\\\n", b"\"\\x4\n"] {
        assert_eq!(err(input), ProtoError::UnbalancedQuotes, "{input:?}");
    }
}

#[test]
fn a_hex_escape_split_at_every_byte() {
    let input = b"SET \"\\x41\" 1\r\n";
    for k in 0..input.len() {
        assert!(matches!(run(&input[..k], &lim()), Ok(Out::Incomplete(m)) if m > k && m <= input.len()), "{k}");
    }
    assert_eq!(cmd(input), v(&[b"SET", b"A", b"1"]));
}

#[test]
fn nul_in_an_inline_line_is_an_error() {
    assert_eq!(err(b"GET a\0b\n"), ProtoError::NulInInline);
    // Detected before the newline arrives (the NUL will be in the line whatever follows).
    assert_eq!(err(b"\0"), ProtoError::NulInInline);
    assert_eq!(err(b"GET \"\0"), ProtoError::NulInInline);
    // A NUL after the line belongs to the next request.
    assert_eq!(run(b"PING\n\0", &lim()).unwrap(), Out::Command(v(&[b"PING"]), 5));
}

#[test]
fn inline_lines_need_their_newline_within_the_limit() {
    let l = Limits { max_inline: 6, ..lim() };
    assert_eq!(run(b"abcde\n", &l).unwrap(), Out::Command(v(&[b"abcde"]), 6));
    assert_eq!(run(b"abcde", &l), Ok(Out::Incomplete(6)));
    assert_eq!(err_with(b"abcdef", &l), ProtoError::TooBigInline);
    assert_eq!(err_with(b"abcdef\n", &l), ProtoError::TooBigInline);
    // CR at the very end: still waiting for the LF.
    assert_eq!(run(b"abcd\r", &l), Ok(Out::Incomplete(6)));
    let long = vec![b'a'; Limits::INLINE_MAX];
    assert_eq!(err(&long), ProtoError::TooBigInline);
    assert_eq!(run(&long[1..], &lim()), Ok(Out::Incomplete(Limits::INLINE_MAX)));
    let mut ok = long[2..].to_vec();
    ok.extend_from_slice(b"\r\n");
    assert_eq!(run(&ok, &lim()).unwrap(), Out::Command(vec![long[2..].to_vec()], Limits::INLINE_MAX));
}

#[test]
fn scratch_too_small_is_a_distinct_error() {
    let mut scratch = [0u8; 3];
    assert_eq!(run_with::<4>(b"\"abc\\n\"\n", &lim(), &mut scratch), Err(ProtoError::ScratchTooSmall));
    assert_eq!(run_with::<4>(b"a\"b\"c\n", &lim(), &mut scratch), Err(ProtoError::UnbalancedQuotes));
    assert_eq!(run_with::<4>(b"\"ab\\n\"\n", &lim(), &mut scratch).unwrap(), Out::Command(v(&[b"ab\n"]), 7));
    // Scratch is shared by all of a request's arguments, back to back.
    assert_eq!(run_with::<4>(b"\"a\\n\" \"\\nb\"\n", &lim(), &mut scratch), Err(ProtoError::ScratchTooSmall));
    let mut scratch = [0u8; 4];
    assert_eq!(
        run_with::<4>(b"\"a\\n\" \"\\nb\"\n", &lim(), &mut scratch).unwrap(),
        Out::Command(v(&[b"a\n", b"\nb"]), 12)
    );
    // Unescaped arguments never need scratch.
    assert_eq!(run_with::<4>(b"abc \"def\"\n", &lim(), &mut []).unwrap(), Out::Command(v(&[b"abc", b"def"]), 10));
}

// ---- Error text ----

#[test]
fn errors_display_redis_text() {
    let cases = [
        (ProtoError::InvalidMultibulkLength, "Protocol error: invalid multibulk length"),
        (ProtoError::InvalidBulkLength, "Protocol error: invalid bulk length"),
        (ProtoError::ExpectedDollar(b':'), "Protocol error: expected '$', got ':'"),
        (ProtoError::ExpectedDollar(b'\r'), "Protocol error: expected '$', got ' '"),
        (ProtoError::ExpectedDollar(b'\n'), "Protocol error: expected '$', got ' '"),
        (ProtoError::ExpectedDollar(0xff), "Protocol error: expected '$', got '?'"),
        (ProtoError::ExpectedDollar(0), "Protocol error: expected '$', got '?'"),
        (ProtoError::ExpectedDollar(0x7f), "Protocol error: expected '$', got '?'"),
        (ProtoError::ExpectedDollar(b'\t'), "Protocol error: expected '$', got '?'"),
        (ProtoError::ExpectedDollar(b' '), "Protocol error: expected '$', got ' '"),
        (ProtoError::ExpectedDollar(b'~'), "Protocol error: expected '$', got '~'"),
        (ProtoError::TooBigMbulkCount, "Protocol error: too big mbulk count string"),
        (ProtoError::TooBigBulkCount, "Protocol error: too big bulk count string"),
        (ProtoError::TooBigInline, "Protocol error: too big inline request"),
        (ProtoError::NulInInline, "Protocol error: NUL byte in inline request"),
        (ProtoError::UnbalancedQuotes, "Protocol error: unbalanced quotes in request"),
        (ProtoError::ExpectedCrlf, "Protocol error: expected CRLF"),
        (ProtoError::TooManyArgs, "Protocol error: too many arguments"),
        (ProtoError::FrameTooBig, "Protocol error: request too big"),
        (ProtoError::ScratchTooSmall, "internal error: inline scratch buffer too small"),
    ];
    for (e, text) in cases {
        assert_eq!(e.to_string(), text);
        assert!(!text.contains(['\r', '\n']));
    }
}

/// Parses growing prefixes of `input` (one byte more each time, from `first` bytes) with one resume state: each gives
/// what `parse` gives. Returns the last result.
fn resumed_byte_by_byte(input: &[u8], first: usize, limits: &Limits) -> Result<Out, ProtoError> {
    let mut scratch = vec![0; limits.max_inline];
    let mut resume = Resume::default();
    let mut last = Ok(Out::Incomplete(1));
    for k in first..=input.len() {
        last = run_resumed(&input[..k], limits, &mut scratch, &mut resume);
        assert_eq!(last, run(&input[..k], limits), "{} of {}", k, input.escape_ascii());
        if !matches!(last, Ok(Out::Incomplete(_))) {
            break;
        }
    }
    last
}

#[test]
fn a_resumed_request_equals_a_whole_one_from_every_first_split() {
    let args = v(&[b"MSET", b"", b"\r\n$1", b"0123456789", b"x"]);
    let input = multibulk(&args);
    for first in 0..=input.len() {
        assert_eq!(resumed_byte_by_byte(&input, first, &lim()), Ok(Out::Command(args.clone(), input.len())));
        // In two pieces.
        let (mut s, mut resume) = (vec![0; 64], Resume::default());
        let _ = run_resumed(&input[..first], &lim(), &mut s, &mut resume);
        let whole = run_resumed(&input, &lim(), &mut s, &mut resume);
        assert_eq!(whole, Ok(Out::Command(args.clone(), input.len())), "split at {first}");
    }
    assert_eq!(resumed_byte_by_byte(b"*0\r\n", 0, &lim()), Ok(Out::Empty(4)));
    assert_eq!(resumed_byte_by_byte(b"*-1\r\n", 0, &lim()), Ok(Out::Empty(5)));
    assert_eq!(resumed_byte_by_byte(b"GET \"a\\x41\"\r\n", 0, &lim()), Ok(Out::Command(v(&[b"GET", b"aA"]), 13)));
}

#[test]
fn a_resumed_request_reports_errors_of_later_arguments() {
    let small = Limits { max_bulk_len: 100, max_args: 3, max_inline: 16, max_frame: 40 };
    for (tail, limits, want) in [
        (&b"!1\r\na\r\n"[..], lim(), ProtoError::ExpectedDollar(b'!')),
        (b"$-1\r\n", lim(), ProtoError::InvalidBulkLength),
        (b"$01\r\n", lim(), ProtoError::InvalidBulkLength),
        (b"$1\rx", lim(), ProtoError::ExpectedCrlf),
        (b"$1\r\nabc", lim(), ProtoError::ExpectedCrlf),
        (b"$101\r\n", small, ProtoError::InvalidBulkLength),
        (b"$30\r\n", small, ProtoError::FrameTooBig),
        (b"$000000000000000000", small, ProtoError::TooBigBulkCount),
    ] {
        let input = [b"*3\r\n$3\r\nSET\r\n", tail].concat();
        for first in 0..=input.len() {
            assert_eq!(resumed_byte_by_byte(&input, first, &limits), Err(want), "{}", input.escape_ascii());
        }
    }
    assert_eq!(resumed_byte_by_byte(b"*4\r\n", 0, &small), Err(ProtoError::TooManyArgs));
}

/// The state is default again after a command, an empty request and an error, so the next request starts afresh.
#[test]
fn the_resume_state_is_reset_after_each_outcome() {
    let mut s = vec![0; 64];
    let mut resume = Resume::default();
    let start = b"*2\r\n$1\r\na\r\n$";
    let next = v(&[b"PING"]);
    for (end, ok) in [(&b"1\r\nb\r\n"[..], true), (b"x\r\n", false)] {
        assert_eq!(run_resumed(start, &lim(), &mut s, &mut resume), Ok(Out::Incomplete(13)));
        assert_ne!(resume, Resume::default());
        assert_eq!(run_resumed(&[&start[..], end].concat(), &lim(), &mut s, &mut resume).is_ok(), ok);
        assert_eq!(resume, Resume::default());
        for (input, want) in
            [(&b"*0\r\n"[..], Out::Empty(4)), (b"*1\r\n$4\r\nPING\r\n", Out::Command(next.clone(), 14))]
        {
            assert_eq!(run_resumed(input, &lim(), &mut s, &mut resume), Ok(want));
            assert_eq!(resume, Resume::default());
        }
    }
}
