//! `resp::parse` on arbitrary bytes, pipelined: every outcome is in bounds, a prefix of a request is `Incomplete`
//! with a `min_len` no larger than the request, and a parsed command re-encoded as a RESP array (with `Encoder`)
//! parses back to the same arguments.

#![no_main]

use libfuzzer_sys::fuzz_target;
use resp::{Arg, Encoder, Limits, Parsed, Proto, parse};

const LIMITS: Limits = Limits { max_bulk_len: 1 << 16, max_args: 64, max_inline: 1024, max_frame: 1 << 20 };

fn args(input: &[u8], scratch: &[u8], argv: &[Arg]) -> Vec<Vec<u8>> {
    argv.iter()
        .map(|a| {
            let src: &[u8] = if a.in_scratch() { scratch } else { input };
            assert!(a.range().end <= src.len(), "argument {:?} outside its buffer ({} bytes)", a.range(), src.len());
            a.get(input, scratch).to_vec()
        })
        .collect()
}

fuzz_target!(|data: &[u8]| {
    let mut scratch = vec![0u8; LIMITS.max_inline];
    let mut argv = [Arg::default(); 64];
    let mut input = data;
    for _ in 0..64 {
        match parse(input, &LIMITS, &mut scratch, &mut argv) {
            Ok(Parsed::Command { argc, consumed }) => {
                assert!((1..=argv.len()).contains(&argc) && (1..=input.len()).contains(&consumed));
                let got = args(input, &scratch, &argv[..argc]);
                // Every decision depends only on the bytes up to it: the request alone parses the same, and its
                // prefixes are incomplete, needing no more than the whole request.
                let mut again = vec![0u8; LIMITS.max_inline];
                let whole = parse(&input[..consumed], &LIMITS, &mut again, &mut argv);
                assert_eq!(whole, Ok(Parsed::Command { argc, consumed }));
                assert_eq!(args(&input[..consumed], &again, &argv[..argc]), got);
                for cut in [consumed - 1, consumed / 2] {
                    match parse(&input[..cut], &LIMITS, &mut again, &mut argv) {
                        Ok(Parsed::Incomplete { min_len }) => assert!(min_len > cut && min_len <= consumed),
                        other => panic!("prefix of {cut} of a {consumed}-byte request: {other:?}"),
                    }
                }
                // Re-encoded as a multibulk request, it parses back to the same arguments.
                let mut buf = vec![0u8; got.iter().map(|a| a.len() + 32).sum::<usize>() + 32];
                let mut enc = Encoder::new(&mut buf, Proto::Resp2);
                enc.array(argc).expect("room for the array header");
                for a in &got {
                    enc.bulk(a).expect("room for the bulk string");
                }
                let encoded = enc.written().to_vec();
                let r = parse(&encoded, &LIMITS, &mut again, &mut argv);
                assert_eq!(r, Ok(Parsed::Command { argc, consumed: encoded.len() }));
                assert_eq!(args(&encoded, &again, &argv[..argc]), got);
                input = &input[consumed..];
            }
            Ok(Parsed::Empty { consumed }) => {
                assert!((1..=input.len()).contains(&consumed));
                input = &input[consumed..];
            }
            Ok(Parsed::Incomplete { min_len }) => {
                assert!(min_len > input.len());
                break;
            }
            Err(_) => break,
        }
    }
});
