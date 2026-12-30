//! The Redis stage of `cargo xtask e2e` (roadmap 4.5): against the guest's Redis server (10.0.2.15:6379, forwarded to
//! a host port), with the real `redis-cli` (package `redis-tools`; a missing one is a clear error) and a raw RESP
//! client:
//!
//! 1. every supported command and its error replies, compared exactly with redis-cli's `--no-raw` output (RESP2 nil,
//!    integers and errors as redis-cli prints them), including what an interactive redis-cli sends on connect
//!    (`COMMAND DOCS`);
//! 2. commands on stdin (redis-cli's non-interactive mode) and `redis-cli --pipe` (20 000 pipelined commands, every
//!    reply counted, the values checked after);
//! 3. pipelining across cores: thousands of commands on keys of every core written at once on one connection; the
//!    replies must be byte-exact and in request order;
//!    and MSET, multi-key DEL and MSETNX over keys of every core while other connections read them one by one: a
//!    reader that saw one key's new value never sees another's older one after it (ADR 0012);
//!    and MGETs of a thousand keys of every core (absent, small and large values), pipelined, byte-exact;
//! 4. a large value (4 MiB) through `redis-cli -x SET` and back with `GET`, byte-exact; and the largest value (~8 MiB;
//!    one byte more is refused at its header) over the raw client;
//! 5. a protocol error answered with Redis's text and the connection closed; QUIT closes too;
//! 6. figures (logged, not asserted): GET round trip median and p99 on one connection, pipelined throughput.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use crate::{Result, e2e::Tagged};

/// What the stage measured.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RedisNumbers {
    /// Checks that passed (commands compared, pipelines, values).
    pub checks: usize,
    pub get_median: Duration,
    pub get_p99: Duration,
    /// Pipelined commands per second on one connection.
    pub pipelined_per_sec: f64,
    /// Connects the guest reset before a socket took one (no listen backlog: right after 16 closes, a connect may
    /// land before every socket listens again); logged, so a rise shows.
    pub connect_retries: u32,
}

const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Round trips measured.
const ROUND_TRIPS: usize = 2000;

/// Checks once per process that `redis-cli` runs.
pub fn redis_cli_available() -> Result<()> {
    static CHECK: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    CHECK
        .get_or_init(|| match Command::new("redis-cli").arg("--version").output() {
            Ok(out) if out.status.success() => Ok(()),
            _ => Err("`redis-cli` not found: the e2e Redis checks need it; install redis-tools (e.g. Debian/Ubuntu \
                      `sudo apt install redis-tools`)"
                .to_owned()),
        })
        .clone()
        .map_err(Into::into)
}

pub type Check<T> = std::result::Result<T, String>;

/// `redis-cli -h 127.0.0.1 -p <port> --no-raw <args>`: its stdout without the final newline.
pub fn cli(port: u16, args: &[&str]) -> Check<String> {
    let out = Command::new("redis-cli")
        .args(["-h", "127.0.0.1", "-p", &port.to_string(), "--no-raw"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("running redis-cli: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.stderr.is_empty() {
        return Err(format!("redis-cli {args:?}: stderr {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned())
}

/// redis-cli with `input` on stdin and `args`; its stdout.
pub fn cli_stdin(port: u16, args: &[&str], input: &[u8]) -> Check<Vec<u8>> {
    let mut child = Command::new("redis-cli")
        .args(["-h", "127.0.0.1", "-p", &port.to_string()])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running redis-cli: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output().map_err(|e| format!("redis-cli: {e}"))?;
    writer.join().map_err(|_| "stdin writer panicked")?.map_err(|e| format!("writing redis-cli's stdin: {e}"))?;
    if !out.status.success() {
        return Err(format!("redis-cli {args:?} failed: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(out.stdout)
}

/// (redis-cli arguments, its exact `--no-raw` output): every supported command and its errors, in order (each
/// depends on the ones before). Keys land on whatever core the boot's seed gives them; the pipeline check covers
/// every core.
pub const TRANSCRIPT: &[(&str, &str)] = &[
    ("FLUSHALL", "OK"),
    ("PING", "PONG"),
    ("PING hello", "\"hello\""),
    ("PING a b", "(error) ERR wrong number of arguments for 'ping' command"),
    ("ECHO sifr", "\"sifr\""),
    ("ECHO", "(error) ERR wrong number of arguments for 'echo' command"),
    ("SELECT 0", "OK"),
    ("SELECT 1", "(error) ERR DB index is out of range"),
    ("SELECT x", "(error) ERR value is not an integer or out of range"),
    ("COMMAND", "(empty array)"),
    ("COMMAND DOCS", "(empty array)"),
    ("COMMAND DOCS GET", "(empty array)"),
    ("COMMAND COUNT", "(integer) 23"),
    ("COMMAND COUNT x", "(error) ERR wrong number of arguments for 'command|count' command"),
    ("COMMAND FOO", "(error) ERR unknown subcommand 'FOO'. Try COMMAND HELP."),
    ("HELLO 3", "(error) NOPROTO unsupported protocol version"),
    ("HELLO x", "(error) ERR Protocol version is not an integer or out of range"),
    ("FOO", "(error) ERR unknown command 'FOO', with args beginning with: "),
    ("foo a b", "(error) ERR unknown command 'foo', with args beginning with: 'a' 'b' "),
    ("GET", "(error) ERR wrong number of arguments for 'get' command"),
    ("GET k", "(nil)"),
    ("SET k v", "OK"),
    ("GET k", "\"v\""),
    ("SET k v2 NX", "(nil)"),
    ("SET k w xx", "OK"),
    ("SET other v XX", "(nil)"),
    ("SET k v NX XX", "(error) ERR syntax error"),
    ("SET k v EX 10", "(error) ERR syntax error"),
    ("SET k", "(error) ERR wrong number of arguments for 'set' command"),
    ("GETSET k x", "\"w\""),
    ("GETSET fresh y", "(nil)"),
    ("GETSET k", "(error) ERR wrong number of arguments for 'getset' command"),
    ("STRLEN k", "(integer) 1"),
    ("STRLEN none", "(integer) 0"),
    ("APPEND k yz", "(integer) 3"),
    ("APPEND new abc", "(integer) 3"),
    ("GET k", "\"xyz\""),
    ("INCR k", "(error) ERR value is not an integer or out of range"),
    ("SET n 10", "OK"),
    ("INCR n", "(integer) 11"),
    ("DECR n", "(integer) 10"),
    ("INCRBY n 5", "(integer) 15"),
    ("DECRBY n 20", "(integer) -5"),
    ("INCR counter", "(integer) 1"),
    ("DECR down", "(integer) -1"),
    ("INCRBY n abc", "(error) ERR value is not an integer or out of range"),
    ("INCRBY n 1.5", "(error) ERR value is not an integer or out of range"),
    ("DECRBY n -9223372036854775808", "(error) ERR decrement would overflow"),
    ("INCR", "(error) ERR wrong number of arguments for 'incr' command"),
    ("SET m 9223372036854775807", "OK"),
    ("INCR m", "(error) ERR increment or decrement would overflow"),
    ("SET m -9223372036854775808", "OK"),
    ("DECR m", "(error) ERR increment or decrement would overflow"),
    ("SET z 007", "OK"),
    ("INCR z", "(error) ERR value is not an integer or out of range"),
    ("EXISTS k n m nokey k", "(integer) 4"),
    ("EXISTS", "(error) ERR wrong number of arguments for 'exists' command"),
    ("DEL k nokey k", "(integer) 1"),
    ("DEL", "(error) ERR wrong number of arguments for 'del' command"),
    ("DBSIZE", "(integer) 7"),
    ("KEYS fr*", "1) \"fresh\""),
    ("KEYS c?unter", "1) \"counter\""),
    ("KEYS [a-f]own", "1) \"down\""),
    ("KEYS nomatch*", "(empty array)"),
    ("KEYS", "(error) ERR wrong number of arguments for 'keys' command"),
    ("KEYS a b", "(error) ERR wrong number of arguments for 'keys' command"),
    ("DBSIZE x", "(error) ERR wrong number of arguments for 'dbsize' command"),
    ("FLUSHALL x", "(error) ERR syntax error"),
    ("FLUSHALL SYNC", "OK"),
    ("DBSIZE", "(integer) 0"),
    // Wrong arity of every command that has a fixed or minimum count.
    ("GET a b", "(error) ERR wrong number of arguments for 'get' command"),
    ("GETSET a b c", "(error) ERR wrong number of arguments for 'getset' command"),
    ("STRLEN", "(error) ERR wrong number of arguments for 'strlen' command"),
    ("STRLEN a b", "(error) ERR wrong number of arguments for 'strlen' command"),
    ("APPEND a", "(error) ERR wrong number of arguments for 'append' command"),
    ("APPEND a b c", "(error) ERR wrong number of arguments for 'append' command"),
    ("INCR a b", "(error) ERR wrong number of arguments for 'incr' command"),
    ("DECR", "(error) ERR wrong number of arguments for 'decr' command"),
    ("DECR a b", "(error) ERR wrong number of arguments for 'decr' command"),
    ("INCRBY a", "(error) ERR wrong number of arguments for 'incrby' command"),
    ("INCRBY a 1 2", "(error) ERR wrong number of arguments for 'incrby' command"),
    ("DECRBY a", "(error) ERR wrong number of arguments for 'decrby' command"),
    ("ECHO a b", "(error) ERR wrong number of arguments for 'echo' command"),
    ("SELECT", "(error) ERR wrong number of arguments for 'select' command"),
    ("SELECT 0 1", "(error) ERR wrong number of arguments for 'select' command"),
    ("SELECT 9999999999", "(error) ERR value is out of range"),
    ("COMMAND COUNT", "(integer) 23"),
    ("HELLO 2 x", "(error) ERR Syntax error in HELLO option 'x'"),
    // Not an integer, for every INCR-family command; a failed command changes nothing.
    ("SET s abc", "OK"),
    ("DECR s", "(error) ERR value is not an integer or out of range"),
    ("INCRBY s 1", "(error) ERR value is not an integer or out of range"),
    ("DECRBY s 1", "(error) ERR value is not an integer or out of range"),
    ("SET s1 1", "OK"),
    ("INCRBY s1 99999999999999999999", "(error) ERR value is not an integer or out of range"),
    ("INCRBY s1 +1", "(error) ERR value is not an integer or out of range"),
    ("INCRBY s1 01", "(error) ERR value is not an integer or out of range"),
    ("GET s1", "\"1\""),
    ("APPEND s 1", "(integer) 4"),
    // Overflow both ways at the edges, and the edges themselves.
    ("SET p 9223372036854775800", "OK"),
    ("INCRBY p 8", "(error) ERR increment or decrement would overflow"),
    ("DECRBY p -8", "(error) ERR increment or decrement would overflow"),
    ("INCRBY p 7", "(integer) 9223372036854775807"),
    ("SET q -9223372036854775800", "OK"),
    ("DECRBY q 9", "(error) ERR increment or decrement would overflow"),
    ("DECRBY q 8", "(integer) -9223372036854775808"),
    ("INCRBY q -1", "(error) ERR increment or decrement would overflow"),
    ("INCRBY fresh2 -9223372036854775808", "(integer) -9223372036854775808"),
    // NX/XX: repeats allowed, mixed refused, case-insensitive.
    ("SET nx a nx nx", "OK"),
    ("SET nx b NX NX", "(nil)"),
    ("SET nx c xx NX", "(error) ERR syntax error"),
    ("SET nx c XX xx", "OK"),
    ("GET nx", "\"c\""),
    ("SET nx2 c XX", "(nil)"),
    ("GET nx2", "(nil)"),
    ("EXISTS nx nx nx2", "(integer) 2"),
    ("DEL nx nx2 nx", "(integer) 1"),
    // Several keys, over whatever cores the seed gives: all or nothing, the last value of a key named twice.
    ("MSET m1 a m2 b m3 c m4 d m5 e m6 f", "OK"),
    ("GET m1", "\"a\""),
    ("GET m6", "\"f\""),
    ("mset m1 x m1 y", "OK"),
    ("GET m1", "\"y\""),
    ("MGET m1 m2 nokey m3 m1", "1) \"y\"\n2) \"b\"\n3) (nil)\n4) \"c\"\n5) \"y\""),
    ("mget nokey", "1) (nil)"),
    ("MGET", "(error) ERR wrong number of arguments for 'mget' command"),
    ("MSET m1", "(error) ERR wrong number of arguments for 'mset' command"),
    ("MSET m1 z m2", "(error) ERR wrong number of arguments for 'mset' command"),
    ("GET m1", "\"y\""),
    ("MSETNX n1 1 n2 2 n3 3 n4 4 m6 no", "(integer) 0"),
    ("EXISTS n1 n2 n3 n4", "(integer) 0"),
    ("MSETNX n1 1 n2 2 n3 3 n4 4 n1 5", "(integer) 1"),
    ("INCR n1", "(integer) 6"),
    ("MSETNX n4 x", "(integer) 0"),
    ("MSETNX n5 x", "(integer) 1"),
    ("MSETNX n6", "(error) ERR wrong number of arguments for 'msetnx' command"),
    ("MSETNX n6 1 n7", "(error) ERR wrong number of arguments for 'msetnx' command"),
    ("DEL m1 m2 m3 m4 m5 m6 n1 n2 n3 n4 n5 n6", "(integer) 11"),
    ("FLUSHALL", "OK"),
    ("QUIT", "OK"),
];

/// Runs every check against the Redis server forwarded to 127.0.0.1:`port`.
pub fn checks(port: u16, seed: u64, log: &Tagged) -> Result<RedisNumbers> {
    redis_cli_available()?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut n = RedisNumbers::default();
    let step = |name: &str, f: &mut dyn FnMut() -> Check<()>| -> Result<()> {
        let start = Instant::now();
        f().map_err(|e| format!("e2e redis check `{name}` failed: {e}"))?;
        log.line(&format!("e2e: redis {name}: ok ({:.0} ms)", start.elapsed().as_secs_f64() * 1000.0));
        Ok(())
    };
    step("transcript", &mut || {
        for (args, want) in TRANSCRIPT {
            let argv: Vec<&str> = args.split(' ').collect();
            let got = cli(port, &argv)?;
            if got != *want {
                return Err(format!("`{args}`: redis-cli printed {got:?}, expected {want:?}"));
            }
        }
        Ok(())
    })?;
    n.checks += TRANSCRIPT.len();
    step("commands on stdin", &mut || {
        let out = cli_stdin(port, &[], b"SET a 1\nINCR a\nGET a\nGET nokey\nFOO\nDEL a\n")?;
        // redis-cli's raw mode prints an error reply with an empty line after it.
        let want = "OK\n2\n2\n\nERR unknown command 'FOO', with args beginning with: \n\n1\n";
        let got = String::from_utf8_lossy(&out);
        if got != want { Err(format!("printed {got:?}, expected {want:?}")) } else { Ok(()) }
    })?;
    n.checks += 1;
    step("redis-cli --pipe", &mut || pipe_mode(port))?;
    n.checks += 1;
    step("pipelined order across cores", &mut || pipelined_order(addr, seed))?;
    n.checks += 1;
    step("MGET over every core", &mut || mget_order(addr, seed))?;
    n.checks += 1;
    step("MSET and MSETNX seen whole", &mut || {
        let (writes, reads) = isolation(addr)?;
        log.line(&format!("e2e: redis: {reads} reads during {writes} multi-key writes, none out of order"));
        Ok(())
    })?;
    n.checks += 1;
    step("large value via redis-cli", &mut || large_value_cli(port, seed))?;
    n.checks += 1;
    step("large value via raw client", &mut || large_value_raw(addr, seed))?;
    n.checks += 1;
    step("protocol error closes", &mut || {
        expect_reply_then_close(addr, b"*1\r\n$x\r\nPING\r\n", b"-ERR Protocol error: invalid bulk length\r\n")?;
        expect_reply_then_close(
            addr,
            b"PING\r\n*1\r\n$4\r\nPINGxx",
            b"+PONG\r\n-ERR Protocol error: expected CRLF\r\n",
        )?;
        expect_reply_then_close(addr, b"*2\r\n$3\r\nGET\r\n:1\r\n", b"-ERR Protocol error: expected '$', got ':'\r\n")?;
        expect_reply_then_close(
            addr,
            b"ECHO \"unbalanced\r\n",
            b"-ERR Protocol error: unbalanced quotes in request\r\n",
        )?;
        expect_reply_then_close(addr, b"PING\r\nQUIT\r\nPING\r\n", b"+PONG\r\n+OK\r\n")
    })?;
    n.checks += 1;
    step("disconnects mid-pipeline, then every socket serves again", &mut || disconnects_mid_pipeline(addr, seed))?;
    n.checks += 1;
    let mut times = Vec::new();
    step("GET round trips", &mut || {
        (times, n.connect_retries) = round_trips(addr)?;
        Ok(())
    })?;
    times.sort_unstable();
    n.get_median = crate::e2e::percentile(&times, 50);
    n.get_p99 = crate::e2e::percentile(&times, 99);
    step("pipelined throughput", &mut || {
        n.pipelined_per_sec = throughput(addr)?;
        Ok(())
    })?;
    log.line(&format!(
        "e2e: redis: {ROUND_TRIPS} GET round trips: median {} us, p99 {} us; pipelined SET/GET on one connection: \
         {:.0} k commands/s; {} connects reset before a socket took one",
        n.get_median.as_micros(),
        n.get_p99.as_micros(),
        n.pipelined_per_sec / 1000.0,
        n.connect_retries
    ));
    Ok(n)
}

/// `redis-cli --pipe` with 10 000 SETs and 10 000 INCRs: every reply counted without errors, then spot values.
fn pipe_mode(port: u16) -> Check<()> {
    let mut input = Vec::new();
    for i in 0..10_000 {
        input.extend(resp(&[b"SET", format!("pipe:{i}").as_bytes(), i.to_string().as_bytes()]));
    }
    for i in 0..10_000 {
        input.extend(resp(&[b"INCR", format!("pipe:{i}").as_bytes()]));
    }
    let out = String::from_utf8_lossy(&cli_stdin(port, &["--pipe"], &input)?).into_owned();
    if !out.contains("errors: 0, replies: 20000") {
        return Err(format!("redis-cli --pipe printed {out:?}"));
    }
    for i in [0, 1, 4999, 9999] {
        let got = cli(port, &["GET", &format!("pipe:{i}")])?;
        if got != format!("\"{}\"", i + 1) {
            return Err(format!("pipe:{i} is {got}"));
        }
    }
    let size = cli(port, &["DBSIZE"])?;
    if size != "(integer) 10000" {
        return Err(format!("DBSIZE after --pipe: {size}"));
    }
    if cli(port, &["FLUSHALL"])? != "OK" {
        return Err("FLUSHALL".to_owned());
    }
    Ok(())
}

/// One request in RESP.
pub fn resp(args: &[&[u8]]) -> Vec<u8> {
    let mut v = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        v.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        v.extend_from_slice(a);
        v.extend_from_slice(b"\r\n");
    }
    v
}

pub fn connect(addr: SocketAddr) -> Check<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
            Ok(s) => {
                s.set_nodelay(true).map_err(|e| e.to_string())?;
                s.set_read_timeout(Some(IO_TIMEOUT)).map_err(|e| e.to_string())?;
                s.set_write_timeout(Some(IO_TIMEOUT)).map_err(|e| e.to_string())?;
                return Ok(s);
            }
            Err(e) if Instant::now() >= deadline => return Err(format!("connect: {e}")),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// A connection a server socket took, proven by a PING answered, and how many connects were reset before it: the
/// guest has a fixed set of sockets and no listen backlog, so a connect that lands while the sockets of just-closed
/// connections are still closing (their FIN handshake) is accepted by slirp on the host and then reset by the guest
/// (as for the echo server, `e2e::open`). Rare (about 1 in 100 right after 16 closes); retried until a deadline.
pub fn connect_served(addr: SocketAddr) -> Check<(TcpStream, u32)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut retries = 0;
    loop {
        let mut s = connect(addr)?;
        match exchange(&mut s, &resp(&[b"PING"]), 7) {
            Ok(reply) if reply == b"+PONG\r\n" => return Ok((s, retries)),
            Ok(reply) => return Err(format!("PING answered {:?}", String::from_utf8_lossy(&reply))),
            Err(e) if Instant::now() >= deadline => {
                return Err(format!("no socket served a connection after {retries} retries: {e}"));
            }
            Err(_) => {
                retries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Writes `input` (from a thread, so neither side's window fills) and reads until `want.len()` bytes came back.
pub fn exchange(stream: &mut TcpStream, input: &[u8], want_len: usize) -> Check<Vec<u8>> {
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let input = input.to_vec();
    let w = std::thread::spawn(move || writer.write_all(&input));
    let mut out = vec![0u8; want_len];
    let mut got = 0;
    while got < want_len {
        match stream.read(&mut out[got..]) {
            Ok(0) => return Err(format!("connection closed after {got} of {want_len} reply bytes")),
            Ok(k) => got += k,
            Err(e) => return Err(format!("read after {got} of {want_len} reply bytes: {e}")),
        }
    }
    w.join().map_err(|_| "writer panicked")?.map_err(|e| format!("write: {e}"))?;
    Ok(out)
}

fn compare(got: &[u8], want: &[u8]) -> Check<()> {
    if got == want {
        return Ok(());
    }
    let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
    let from = at.saturating_sub(40);
    Err(format!(
        "replies differ at byte {at}: got {:?}, expected {:?}",
        String::from_utf8_lossy(&got[from..(at + 40).min(got.len())]),
        String::from_utf8_lossy(&want[from..(at + 40).min(want.len())])
    ))
}

/// 6000 commands on 500 keys (spread over every core by the hash) in one write; the replies in order, byte-exact.
fn pipelined_order(addr: SocketAddr, seed: u64) -> Check<()> {
    let mut input = Vec::new();
    let mut want = Vec::new();
    let mut model = std::collections::HashMap::<String, i64>::new();
    let mut x = seed | 1;
    for i in 0..6000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let key = format!("ord:{}", x % 500);
        match i % 4 {
            0 => {
                input.extend(resp(&[b"SET", key.as_bytes(), i.to_string().as_bytes()]));
                want.extend_from_slice(b"+OK\r\n");
                model.insert(key, i);
            }
            1 => {
                input.extend(resp(&[b"INCR", key.as_bytes()]));
                let v = model.entry(key).or_insert(0);
                *v += 1;
                want.extend(format!(":{v}\r\n").into_bytes());
            }
            2 => {
                input.extend(resp(&[b"GET", key.as_bytes()]));
                match model.get(&key) {
                    Some(v) => {
                        let s = v.to_string();
                        want.extend(format!("${}\r\n{s}\r\n", s.len()).into_bytes());
                    }
                    None => want.extend_from_slice(b"$-1\r\n"),
                }
            }
            _ => {
                input.extend(resp(&[b"PING"]));
                want.extend_from_slice(b"+PONG\r\n");
            }
        }
    }
    input.extend(resp(&[b"DBSIZE"]));
    want.extend(format!(":{}\r\n", model.len()).into_bytes());
    input.extend(resp(&[b"FLUSHALL"]));
    want.extend_from_slice(b"+OK\r\n");
    let mut s = connect(addr)?;
    let got = exchange(&mut s, &input, want.len())?;
    compare(&got, &want)
}

fn value(len: usize, seed: u64) -> Vec<u8> {
    // Printable (redis-cli -x reads it from a file and prints it back with --raw).
    crate::e2e::pseudo_random(len, seed).into_iter().map(|b| b'a' + b % 26).collect()
}

/// 4 MiB with `redis-cli -x SET` (the value from stdin), back with `GET` (`--raw`: the bytes and a newline).
fn large_value_cli(port: u16, seed: u64) -> Check<()> {
    let v = value(4 << 20, seed);
    let out = cli_stdin(port, &["-x", "SET", "big"], &v)?;
    if out != b"OK\n" {
        return Err(format!("SET printed {:?}", String::from_utf8_lossy(&out)));
    }
    let back = cli_stdin(port, &["--raw", "GET", "big"], b"")?;
    if back.len() != v.len() + 1 || back[..v.len()] != v[..] {
        return Err(format!("GET gave {} bytes back for {}", back.len(), v.len()));
    }
    if cli(port, &["STRLEN", "big"])? != format!("(integer) {}", v.len()) {
        return Err("STRLEN".to_owned());
    }
    if cli(port, &["DEL", "big"])? != "(integer) 1" { Err("DEL".to_owned()) } else { Ok(()) }
}

/// The kernel's largest value (`MAX_VALUE` in `kernel/src/kv/server.rs`: what one 8 MiB heap block holds).
const MAX_VALUE: usize = (8 << 20) - 32 * 1024 - 1024;

/// The largest value SET and GET on one raw connection, byte-exact (binary bytes); one byte more is refused at its
/// `$` header (nothing of it sent) with Redis's error, and the connection closes.
fn large_value_raw(addr: SocketAddr, seed: u64) -> Check<()> {
    let header = format!("*3\r\n$3\r\nSET\r\n$6\r\nbigraw\r\n${}\r\n", MAX_VALUE + 1);
    expect_reply_then_close(addr, header.as_bytes(), b"-ERR Protocol error: invalid bulk length\r\n")?;
    let v = crate::e2e::pseudo_random(MAX_VALUE, seed ^ 0xB16);
    let mut s = connect(addr)?;
    let mut input = resp(&[b"SET", b"bigraw", &v]);
    input.extend(resp(&[b"GET", b"bigraw"]));
    input.extend(resp(&[b"DEL", b"bigraw"]));
    let mut want = b"+OK\r\n".to_vec();
    want.extend(format!("${}\r\n", v.len()).into_bytes());
    want.extend_from_slice(&v);
    want.extend_from_slice(b"\r\n:1\r\n");
    let got = exchange(&mut s, &input, want.len())?;
    compare(&got, &want)
}

/// Sends `input` and expects exactly `want` back, then the server's close.
fn expect_reply_then_close(addr: SocketAddr, input: &[u8], want: &[u8]) -> Check<()> {
    let mut s = connect(addr)?;
    s.write_all(input).map_err(|e| format!("write: {e}"))?;
    let mut got = Vec::new();
    // Until EOF: the server closes after the error.
    s.read_to_end(&mut got).map_err(|e| format!("read (did the server close?): {e}"))?;
    compare(&got, want).map_err(|e| format!("{:?}: {e}", String::from_utf8_lossy(input)))
}

/// Clients that vanish mid-pipeline (more of them than the server has sockets): each sends thousands of INCRs over
/// keys of every core and GETs of a large value, reads a little and closes with replies still coming (unread data:
/// the host resets the connection). Afterwards all 16 sockets serve again at once (none is lost to a connection that
/// died with requests in flight), and every counter is a whole number of INCRs between 0 and the number sent (each
/// INCR ran at most once).
fn disconnects_mid_pipeline(addr: SocketAddr, seed: u64) -> Check<()> {
    const ROUNDS: usize = 24;
    const KEYS: usize = 64;
    const INCRS: usize = 3000;
    let big = value(256 << 10, seed ^ 0xD15C);
    let mut s = connect(addr)?;
    let _ = exchange(&mut s, &resp(&[b"SET", b"dc:big", &big]), 5)?;
    drop(s);
    let mut sent = [0u64; KEYS];
    for round in 0..ROUNDS {
        let mut input = Vec::new();
        for i in 0..INCRS {
            let k = (i * 7 + round) % KEYS;
            sent[k] += 1;
            input.extend(resp(&[b"INCR", format!("dc:{k}").as_bytes()]));
            if i % 500 == 0 {
                input.extend(resp(&[b"GET", b"dc:big"]));
            }
        }
        let mut s = connect(addr)?;
        // The pipeline may not all go in before the close: that is the point.
        let mut writer = s.try_clone().map_err(|e| e.to_string())?;
        let w = std::thread::spawn(move || {
            let _ = writer.write_all(&input);
        });
        let mut first = [0u8; 64];
        s.read_exact(&mut first).map_err(|e| format!("round {round}: no first reply: {e}"))?;
        if !first.starts_with(b":") {
            return Err(format!("round {round}: first reply {:?}", String::from_utf8_lossy(&first)));
        }
        let _ = s.shutdown(std::net::Shutdown::Both);
        drop(s);
        let _ = w.join();
    }
    // Every socket serves again: 16 connections at once, each answered.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut open = Vec::new();
    while open.len() < 16 {
        let mut s = connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;
        let mut back = [0u8; 7];
        let ok = s.write_all(b"PING\r\n").is_ok() && s.read_exact(&mut back).is_ok() && &back == b"+PONG\r\n";
        if ok {
            open.push(s);
        } else if Instant::now() >= deadline {
            return Err(format!("only {} connections served at once after the disconnects", open.len()));
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // Every counter a whole number of INCRs, none run twice (read on a held connection: all 16 sockets are taken).
    let s = &mut open[0];
    s.set_read_timeout(Some(IO_TIMEOUT)).map_err(|e| e.to_string())?;
    let mut input = Vec::new();
    for k in 0..KEYS {
        input.extend(resp(&[b"GET", format!("dc:{k}").as_bytes()]));
    }
    s.write_all(&input).map_err(|e| format!("write: {e}"))?;
    let mut r = std::io::BufReader::new(&*s);
    for (k, &n) in sent.iter().enumerate() {
        let mut head = String::new();
        std::io::BufRead::read_line(&mut r, &mut head).map_err(|e| format!("dc:{k}: {e}"))?;
        let v: u64 = if head == "$-1\r\n" {
            0
        } else {
            let mut body = String::new();
            std::io::BufRead::read_line(&mut r, &mut body).map_err(|e| format!("dc:{k}: {e}"))?;
            body.trim_end().parse().map_err(|_| format!("dc:{k}: reply {head:?} {body:?}"))?
        };
        if v > n {
            return Err(format!("dc:{k} is {v}, more than the {n} INCRs sent"));
        }
    }
    drop(r);
    let got = exchange(s, &resp(&[b"GET", b"dc:big"]), big.len() + 11)?;
    let mut want = format!("${}\r\n", big.len()).into_bytes();
    want.extend_from_slice(&big);
    want.extend_from_slice(b"\r\n");
    compare(&got, &want)?;
    let _ = exchange(s, &resp(&[b"FLUSHALL"]), 5)?;
    drop(open);
    Ok(())
}

/// Pipelined MGETs of 1000 keys each (a third absent, values of 0 bytes to 4 KB, in an order of their own per request),
/// their replies (hundreds of KB each) byte-exact and in order.
fn mget_order(addr: SocketAddr, seed: u64) -> Check<()> {
    const KEYS: usize = 1000;
    let (mut s, _) = connect_served(addr)?;
    let key = |i: usize| format!("mget:{seed:x}:{i}").into_bytes();
    let value = |i: usize| (i % 3 != 2).then(|| vec![b'a' + (i % 26) as u8; [0, 10, 256, 257, 4000][i % 5]]);
    let mut mset: Vec<Vec<u8>> = vec![b"MSET".to_vec()];
    (0..KEYS).for_each(|i| mset.extend(value(i).map(|v| [key(i), v]).into_iter().flatten()));
    // In two halves: at most 1023 arguments each.
    for half in mset[1..].chunks(KEYS) {
        let args: Vec<&[u8]> = std::iter::once(&mset[0]).chain(half).map(|a| &a[..]).collect();
        let start = Instant::now();
        compare(&exchange(&mut s, &resp(&args), 5)?, b"+OK\r\n")?;
        // A request larger than the guest's receive buffer: 5 s when it waits for the sender's persist timer.
        let took = start.elapsed();
        if took > Duration::from_secs(3) {
            return Err(format!("an MSET of {} arguments took {took:?}: a closed receive window?", args.len()));
        }
    }
    let (mut input, mut want) = (Vec::new(), Vec::new());
    for step in [1, 7, 333] {
        let order: Vec<usize> = (0..KEYS).map(|i| i * step % KEYS).collect();
        let keys: Vec<Vec<u8>> = order.iter().map(|&i| key(i)).collect();
        let args: Vec<&[u8]> = std::iter::once(&b"MGET"[..]).chain(keys.iter().map(|k| &k[..])).collect();
        input.extend(resp(&args));
        want.extend(format!("*{KEYS}\r\n").bytes());
        for i in order {
            match value(i) {
                Some(v) => {
                    want.extend(format!("${}\r\n", v.len()).bytes());
                    want.extend(v);
                    want.extend(b"\r\n");
                }
                None => want.extend(b"$-1\r\n"),
            }
        }
    }
    compare(&exchange(&mut s, &input, want.len())?, &want)?;
    compare(&exchange(&mut s, &resp(&[b"FLUSHALL"]), 5)?, b"+OK\r\n")
}

/// Keys of the isolation check (enough that several cores own some), its readers and how long it runs.
const ISO_KEYS: usize = 12;
const ISO_READERS: usize = 3;
const ISO_TIME: Duration = Duration::from_millis(1500);

/// What a reader of the isolation check may see next: every write gives all keys the same, growing version, so the
/// versions one reader sees, key after key, never go back; and after it saw a key deleted, only newer ones follow.
#[derive(Default)]
struct IsoReader {
    floor: u64,
    nil: bool,
}

impl IsoReader {
    fn see(&mut self, version: Option<u64>) -> Check<()> {
        match version {
            None if !self.nil => {
                self.nil = true;
                self.floor += 1;
            }
            None => {}
            Some(v) if v < self.floor => {
                return Err(format!("read version {v} after a newer state (at least {} expected)", self.floor));
            }
            Some(v) => (self.floor, self.nil) = (v, false),
        }
        Ok(())
    }
}

/// One connection writes `ISO_KEYS` keys again and again with one command (MSET; now and then a DEL and an MSETNX)
/// while the readers GET them one at a time, each after the last reply, in different orders. Writes and reads done.
fn isolation(addr: SocketAddr) -> Check<(u64, u64)> {
    let keys: Vec<Vec<u8>> = (0..ISO_KEYS).map(|i| format!("iso:{i}").into_bytes()).collect();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let stopped = || stop.load(std::sync::atomic::Ordering::Acquire);
    let write = || -> Check<u64> {
        let (mut s, _) = connect_served(addr)?;
        let start = Instant::now();
        let mut version = 0u64;
        while start.elapsed() < ISO_TIME && !stopped() {
            version += 1;
            let value = version.to_string().into_bytes();
            let command = |name: &[u8]| {
                let mut args = vec![name];
                args.extend(keys.iter().flat_map(|k| [&k[..], &value[..]]));
                resp(&args)
            };
            if version.is_multiple_of(4) {
                let mut del: Vec<&[u8]> = vec![b"DEL"];
                del.extend(keys.iter().map(|k| &k[..]));
                let want = format!(":{ISO_KEYS}\r\n:1\r\n");
                compare(&exchange(&mut s, &[resp(&del), command(b"MSETNX")].concat(), want.len())?, want.as_bytes())?;
            } else {
                compare(&exchange(&mut s, &command(b"MSET"), 5)?, b"+OK\r\n")?;
            }
        }
        Ok(version)
    };
    let read = |r: usize| -> Check<u64> {
        let (s, _) = connect_served(addr)?;
        let mut reader = std::io::BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
        let mut s = s;
        let mut seen = IsoReader::default();
        let mut n = 0u64;
        while !stopped() {
            // Steps of 1, 5, 7 through 12 keys: every key, in a different order per reader.
            let key = &keys[n as usize * [1, 5, 7][r % 3] % ISO_KEYS];
            s.write_all(&resp(&[b"GET", key])).map_err(|e| format!("write: {e}"))?;
            let mut line = String::new();
            std::io::BufRead::read_line(&mut reader, &mut line).map_err(|e| format!("read: {e}"))?;
            let version = if line == "$-1\r\n" {
                None
            } else {
                let mut body = String::new();
                std::io::BufRead::read_line(&mut reader, &mut body).map_err(|e| format!("read: {e}"))?;
                Some(body.trim_end().parse().map_err(|_| format!("reply {line:?} {body:?}"))?)
            };
            let name = String::from_utf8_lossy(key).into_owned();
            seen.see(version).map_err(|e| format!("reader {r}, read {n}, {name}: {e}"))?;
            n += 1;
        }
        Ok(n)
    };
    let (writes, reads) = std::thread::scope(|sc| {
        // A thread that ends, for any reason, ends the others.
        let done = |r: Check<u64>| {
            stop.store(true, std::sync::atomic::Ordering::Release);
            r
        };
        let readers: Vec<_> = (0..ISO_READERS).map(|r| sc.spawn(move || done(read(r)))).collect();
        let writes = done(write());
        let reads: Vec<Check<u64>> =
            readers.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("a reader panicked".to_owned()))).collect();
        (writes, reads)
    });
    let reads = reads.into_iter().sum::<Check<u64>>()?;
    let writes = writes?;
    if writes < 8 || reads < 100 {
        return Err(format!("only {writes} writes and {reads} reads: the check saw nothing"));
    }
    if cli(addr.port(), &["FLUSHALL"])? != "OK" {
        return Err("FLUSHALL".to_owned());
    }
    Ok((writes, reads))
}

/// GET round trips on one connection, each timed, and the connects reset before it was served.
fn round_trips(addr: SocketAddr) -> Check<(Vec<Duration>, u32)> {
    // Right after `disconnects_mid_pipeline` closed 16 connections (`connect_served`).
    let (mut s, retries) = connect_served(addr)?;
    let set = resp(&[b"SET", b"rtt", b"0123456789"]);
    let _ = exchange(&mut s, &set, 5)?;
    let get = resp(&[b"GET", b"rtt"]);
    let want = b"$10\r\n0123456789\r\n";
    let mut back = [0u8; 17];
    let mut times = Vec::with_capacity(ROUND_TRIPS);
    for i in 0..ROUND_TRIPS {
        let start = Instant::now();
        s.write_all(&get).map_err(|e| format!("write {i}: {e}"))?;
        s.read_exact(&mut back).map_err(|e| format!("read {i}: {e}"))?;
        times.push(start.elapsed());
        if &back != want {
            return Err(format!("round trip {i}: {:?}", String::from_utf8_lossy(&back)));
        }
    }
    Ok((times, retries))
}

/// 100 000 SET/GET pairs pipelined on one connection; commands per second.
fn throughput(addr: SocketAddr) -> Check<f64> {
    let mut input = Vec::new();
    let mut want = Vec::new();
    let pairs = 50_000;
    for i in 0..pairs {
        let key = format!("tp:{}", i % 1000);
        input.extend(resp(&[b"SET", key.as_bytes(), b"xyz"]));
        input.extend(resp(&[b"GET", key.as_bytes()]));
        want.extend_from_slice(b"+OK\r\n$3\r\nxyz\r\n");
    }
    input.extend(resp(&[b"FLUSHALL"]));
    want.extend_from_slice(b"+OK\r\n");
    let mut s = connect(addr)?;
    let start = Instant::now();
    let got = exchange(&mut s, &input, want.len())?;
    let secs = start.elapsed().as_secs_f64();
    compare(&got, &want)?;
    Ok((2 * pairs + 1) as f64 / secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `MAX_VALUE` is the kernel's.
    #[test]
    fn max_value_matches_the_kernel() {
        let kv = std::fs::read_to_string(crate::workspace_root().join("kernel/src/kv/server.rs")).unwrap();
        assert!(kv.contains("pub const MAX_FRAME: usize = (8 << 20) - 32 * 1024;"));
        assert!(kv.contains("pub const MAX_VALUE: usize = MAX_FRAME - 1024;"));
    }

    #[test]
    fn resp_encodes_multibulk() {
        assert_eq!(resp(&[b"GET", b"k"]), b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n");
        assert_eq!(resp(&[b"ECHO", b""]), b"*2\r\n$4\r\nECHO\r\n$0\r\n\r\n");
    }

    #[test]
    fn the_transcript_covers_every_command_of_the_kernel_s_table() {
        let table = std::fs::read_to_string(crate::workspace_root().join("crates/shard/src/command.rs")).unwrap();
        for name in [
            "ping", "echo", "quit", "select", "hello", "command", "get", "set", "getset", "del", "exists", "incr",
            "decr", "incrby", "decrby", "append", "strlen", "dbsize", "flushall", "mset", "msetnx",
        ] {
            assert!(table.contains(&format!("\"{name}\"")), "{name} not in the table");
            assert!(
                TRANSCRIPT.iter().any(|(args, _)| args.split(' ').next().unwrap().eq_ignore_ascii_case(name)),
                "{name} not in the e2e transcript"
            );
        }
    }

    #[test]
    fn the_isolation_reader_refuses_an_older_version() {
        let run = |seen: &[Option<u64>]| seen.iter().try_fold(IsoReader::default(), |mut r, &v| r.see(v).map(|()| r));
        for ok in [&[None, None, Some(1), Some(1), Some(3)][..], &[Some(3), None, None, Some(4)], &[Some(3), None]] {
            assert!(run(ok).is_ok(), "{ok:?}");
        }
        for bad in [&[Some(3), Some(2)][..], &[Some(3), None, Some(3)], &[Some(3), None, None, Some(3)]] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn compare_points_at_the_first_difference() {
        assert_eq!(compare(b"abc", b"abc"), Ok(()));
        assert!(compare(b"abX", b"abc").unwrap_err().contains("byte 2"));
        assert!(compare(b"ab", b"abc").unwrap_err().contains("byte 2"));
    }
}
