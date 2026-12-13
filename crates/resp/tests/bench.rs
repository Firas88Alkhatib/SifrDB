//! Micro-benchmarks, logged and not asserted: `cargo test -p resp --release --test bench -- --ignored --nocapture`.

use std::hint::black_box;
use std::time::Instant;

use resp::{Arg, Encoder, Limits, Parsed, Proto, parse};

const ROUNDS: u32 = 2_000_000;

fn per_op(name: &str, mut f: impl FnMut()) {
    for _ in 0..ROUNDS / 10 {
        f();
    }
    let start = Instant::now();
    for _ in 0..ROUNDS {
        f();
    }
    println!("{name}: {:.1} ns", start.elapsed().as_nanos() as f64 / f64::from(ROUNDS));
}

#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn parse_and_encode_costs() {
    let limits = Limits::DEFAULT;
    let mut scratch = [0u8; 64];
    // The capacity 4.5 needs for MSET/DEL.
    let mut argv = vec![Arg::default(); 1024];
    let mut parse_one = |input: &[u8]| {
        let input = black_box(input);
        match parse(input, &limits, &mut scratch, &mut argv) {
            Ok(Parsed::Command { argc, consumed }) => {
                black_box((argv[0].get(input, &scratch), argc, consumed));
            }
            other => panic!("{other:?}"),
        }
    };
    per_op("parse SET key value (multibulk)", || parse_one(b"*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n$5\r\nvalue\r\n"));
    per_op("parse GET key (multibulk)", || parse_one(b"*2\r\n$3\r\nGET\r\n$3\r\nkey\r\n"));
    per_op("parse GET key (inline)", || parse_one(b"GET key\r\n"));
    let value = [b'v'; 64];
    let mut buf = [0u8; 256];
    per_op("encode 64-byte bulk reply", || {
        let mut e = Encoder::new(black_box(&mut buf), Proto::Resp3);
        e.bulk(black_box(&value)).unwrap();
        black_box(e.len());
    });
    per_op("encode +OK", || {
        let mut e = Encoder::new(black_box(&mut buf), Proto::Resp3);
        e.simple(b"OK").unwrap();
        black_box(e.len());
    });
}
