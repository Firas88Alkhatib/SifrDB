//! Requests of many arguments larger than the receive ring (roadmap 8.1e): the linearization buffer is parsed on from
//! where the last bytes ended, takes nothing past the request nor much of a malformed one, and forgets its place with
//! the connection.

use alloc::{format, string::String, vec, vec::Vec};

use super::{MemPipe, YieldNow, bulk, cmd, ends_with_n_replies, serve, setup};
use crate::{
    kv::server::{Conn, LIMITS, MAX_ARGS, MAX_FRAME, MAX_VALUE, Shared},
    reactor::block_on,
    time::{self, Duration},
};

const RING: usize = 4096;

/// An MSET of `pairs` pairs (`2 * pairs + 1` arguments), its values of several lengths, and an MGET of the same keys
/// with its reply.
fn many(tag: &str, pairs: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let keys: Vec<Vec<u8>> = (0..pairs).map(|i| format!("{tag}:{i}").into_bytes()).collect();
    let values: Vec<Vec<u8>> = (0..pairs).map(|i| (0..i * 7 % 60).map(|b| (b * 31 + i) as u8).collect()).collect();
    let mut mset: Vec<&[u8]> = Vec::from([&b"MSET"[..]]);
    let mut mget: Vec<&[u8]> = Vec::from([&b"MGET"[..]]);
    let mut want = format!("*{pairs}\r\n").into_bytes();
    for (k, v) in keys.iter().zip(&values) {
        mset.extend([k.as_slice(), v]);
        mget.push(k);
        want.extend(bulk(v));
    }
    (cmd(&mset), cmd(&mget), want)
}

/// Like `serve`, with at most the next of `chunks` bytes arriving per pass.
fn serve_in_chunks(
    conn: &mut Conn,
    sh: &mut Shared,
    pipe: &mut MemPipe,
    input: &[u8],
    chunks: &[usize],
    reply: usize,
) -> Vec<u8> {
    let deadline = time::now() + Duration::from_secs(20);
    let mut chunks = chunks.iter().cycle();
    block_on(async {
        let (mut fed, mut out) = (0, Vec::new());
        while fed < input.len() || out.len() < reply {
            let n = chunks.next().map_or(1, |&c| c).min(input.len() - fed);
            fed += pipe.feed(&input[fed..fed + n]);
            conn.poll(pipe, sh);
            sh.flush_releases();
            out.append(&mut pipe.tx);
            assert!(time::now() < deadline, "fed {fed} of {}, {} bytes back", input.len(), out.len());
            YieldNow(false).await;
        }
        out
    })
}

fn flush(conn: &mut Conn, sh: &mut Shared) {
    let out = serve(conn, sh, &mut MemPipe::new(RING, usize::MAX), &cmd(&[b"FLUSHALL"]), ends_with_n_replies(1));
    assert_eq!(out, b"+OK\r\n");
}

/// 999 arguments through a ring they do not fit, a PING pipelined behind them, in pieces of odd lengths: the MSET's
/// values are exact, the PING is answered (nothing of it was taken with the MSET), and the parser runs far less
/// than once per argument (63 times when written; about 8700 when it took a header line byte by byte).
#[test_case]
fn a_request_of_1000_arguments_larger_than_the_ring_in_odd_chunks() {
    let (mut conn, mut sh) = setup();
    let (mset, mget, values) = many("resume", 499);
    assert!(mset.len() > 4 * RING);
    let input = [mset, cmd(&[b"PING"]), mget, cmd(&[b"PING"])].concat();
    let want = [b"+OK\r\n+PONG\r\n", values.as_slice(), b"+PONG\r\n"].concat();
    for chunks in [&[usize::MAX][..], &[1, 1460, 7, 333, 2], &[13]] {
        let (linearized, parses) = (sh.stats.linearized, sh.stats.lin_parses);
        let mut pipe = MemPipe::new(RING, usize::MAX);
        let out = serve_in_chunks(&mut conn, &mut sh, &mut pipe, &input, chunks, want.len());
        assert!(out == want, "chunks {chunks:?}: {} bytes back of {}", out.len(), want.len());
        assert!(sh.stats.linearized >= linearized + 2, "the requests fitted the ring");
        if chunks[0] == usize::MAX {
            let parses = sh.stats.lin_parses - parses;
            crate::s_println!("kv: {parses} parser calls to linearize an MSET and an MGET of 499 keys");
            assert!(parses < 500, "{parses} parser calls for 1499 arguments");
        }
    }
    assert_eq!(sh.pending_releases(), 0);
    flush(&mut conn, &mut sh);
}

/// A client gone in the middle of a linearized request: its connection's next client starts from nothing, at whatever
/// argument the first one stopped.
#[test_case]
fn a_reused_connection_does_not_resume_the_request_of_the_last_client() {
    let (mut conn, mut sh) = setup();
    let (first, ..) = many("gone", 499);
    let (mset, mget, values) = many("next", 200);
    assert!(mset.len() > RING);
    let input = [mset, mget].concat();
    let want = [b"+OK\r\n", values.as_slice()].concat();
    for cut in [RING + 1, 9000, first.len() - 1] {
        let linearized = sh.stats.linearized;
        let mut pipe = MemPipe::new(RING, usize::MAX);
        let out = serve_in_chunks(&mut conn, &mut sh, &mut pipe, &first[..cut], &[RING], 0);
        assert!(out.is_empty());
        assert_eq!(sh.stats.linearized, linearized + 1, "cut at {cut}: not in the middle of a linearized request");
        assert!(!conn.drain(&mut sh), "nothing was dispatched");
        conn.reuse();
        let out = serve_in_chunks(&mut conn, &mut sh, &mut MemPipe::new(RING, usize::MAX), &input, &[RING], want.len());
        assert!(out == want, "cut at {cut}: {:?}", String::from_utf8_lossy(&out[..out.len().min(200)]));
        conn.reuse();
    }
    flush(&mut conn, &mut sh);
}

/// A protocol error in one of the last arguments of a linearized request: Redis's error text after the replies before
/// it, nothing of the request or of what follows it runs, the connection closes, and its next client is served.
#[test_case]
fn a_protocol_error_in_a_late_argument_of_a_linearized_request() {
    let (mut conn, mut sh) = setup();
    let (mut bad, ..) = many("late", 499);
    let last = bad.windows(9).rposition(|w| w == b"$8\r\nlate:").expect("the last key's header");
    bad[last] = b'!';
    let input = [cmd(&[b"PING"]), bad, cmd(&[b"PING"])].concat();
    let want = b"+PONG\r\n-ERR Protocol error: expected '$', got '!'\r\n";
    let (linearized, errors) = (sh.stats.linearized, sh.stats.protocol_errors);
    let out = serve_in_chunks(&mut conn, &mut sh, &mut MemPipe::new(RING, usize::MAX), &input, &[777], want.len());
    assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(want));
    assert_eq!((sh.stats.linearized, sh.stats.protocol_errors), (linearized + 1, errors + 1));
    assert!(conn.wants_close());
    assert!(!conn.drain(&mut sh));
    conn.reuse();
    let (mset, mget, values) = many("after", 200);
    let input = [cmd(&[b"DBSIZE"]), mset, mget].concat();
    let want = [b":0\r\n+OK\r\n", values.as_slice()].concat();
    let out = serve_in_chunks(&mut conn, &mut sh, &mut MemPipe::new(RING, usize::MAX), &input, &[RING], want.len());
    assert!(out == want, "{:?}", String::from_utf8_lossy(&out[..out.len().min(200)]));
    flush(&mut conn, &mut sh);
}

/// A header line of 64 KiB that never ends, the `*N` one and a `$len` one: refused with Redis's text, after at most two
/// parses per ring's fill (its bytes may wrap) and a few more (about one per byte when an unfinished line was taken
/// byte by byte).
#[test_case]
fn an_endless_header_line_is_parsed_once_per_arrival() {
    let (mut conn, mut sh) = setup();
    for (start, text) in [(&b"*"[..], "too big mbulk count string"), (b"*1\r\n$", "too big bulk count string")] {
        let mut input = start.to_vec();
        input.resize(LIMITS.max_inline + 1000, b'1');
        let want = format!("-ERR Protocol error: {text}\r\n");
        let (linearized, parses) = (sh.stats.linearized, sh.stats.lin_parses);
        let mut pipe = MemPipe::new(RING, usize::MAX);
        let out = serve_in_chunks(&mut conn, &mut sh, &mut pipe, &input, &[RING], want.len());
        assert_eq!(String::from_utf8_lossy(&out), want);
        assert!(conn.wants_close());
        let parses = sh.stats.lin_parses - parses;
        crate::s_println!("kv: {parses} parser calls for a header line of 64 KiB without its end");
        assert_eq!(sh.stats.linearized, linearized + 1);
        assert!(parses <= (2 * LIMITS.max_inline / RING + 5) as u64, "{parses} parser calls");
        assert!(!conn.drain(&mut sh));
        conn.reuse();
    }
}

/// A count above the limit whose digits are split by the ring's end: linearization has begun when it is read.
#[test_case]
fn too_many_arguments_found_while_linearizing() {
    let (mut conn, mut sh) = setup();
    let mut input = vec![b'\n'; RING - 3];
    input.extend(format!("*{}\r\n$4\r\nPING\r\n", MAX_ARGS + 1).into_bytes());
    let want = b"-ERR Protocol error: too many arguments\r\n";
    let linearized = sh.stats.linearized;
    let out = serve_in_chunks(&mut conn, &mut sh, &mut MemPipe::new(RING, usize::MAX), &input, &[RING], want.len());
    assert_eq!(String::from_utf8_lossy(&out), String::from_utf8_lossy(want));
    assert_eq!(sh.stats.linearized, linearized + 1);
    assert!(conn.wants_close());
}

/// A request of `MAX_ARGS` arguments whose first one nearly fills `MAX_FRAME`: the rest cannot fit, and nothing past
/// `MAX_FRAME` is taken from the socket for it (what the arguments left need at least would be 5 KB more).
#[test_case]
fn a_request_that_cannot_fit_takes_no_more_than_the_largest_one() {
    let (mut conn, mut sh) = setup();
    let head = format!("*{MAX_ARGS}\r\n${MAX_VALUE}\r\n").into_bytes();
    let filler = [b'x'; RING];
    // The next argument's announced end is past `MAX_FRAME`; then a full ring more.
    let mut tail = b"\r\n$2000\r\n".to_vec();
    tail.resize(3 * crate::net::SOCKET_BUFFER, b'y');
    let (body, end) = (head.len() + MAX_VALUE, head.len() + MAX_VALUE + tail.len());
    assert!(body + 2 + 10 < MAX_FRAME && body + 2 + 2000 > MAX_FRAME);
    let mut pipe = MemPipe::new(crate::net::SOCKET_BUFFER, usize::MAX);
    let mut fed = 0;
    let mut polls = 0;
    while !conn.wants_close() {
        // The ring is full at every pass.
        while fed < end {
            let n = pipe.feed(match fed {
                f if f < head.len() => &head[f..],
                f if f < body => &filler[..(body - f).min(RING)],
                f => &tail[f - body..],
            });
            if n == 0 {
                break;
            }
            fed += n;
        }
        conn.poll(&mut pipe, &mut sh);
        polls += 1;
        assert!(polls < 1000, "no answer: fed {fed} of {end}");
    }
    let want = "-ERR Protocol error: request too big\r\n";
    assert_eq!(String::from_utf8_lossy(&pipe.tx), want);
    let taken = fed - pipe.rx.len();
    assert!(taken > body && taken <= MAX_FRAME, "{taken} bytes taken, {MAX_FRAME} at most");
}
