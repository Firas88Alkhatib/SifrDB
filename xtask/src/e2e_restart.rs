//! `cargo xtask e2e`'s restart check (roadmap 6.2): what SifrDB acknowledged survives a crash. The release image
//! boots on a private NVMe image of its own (`qemu::NvmeDisk::Persistent`: written for real, created blank for this
//! run and deleted after it), formats its write-ahead log, and takes writes from redis-cli and a raw client: SET,
//! SET NX, GETSET, INCR, DECRBY, APPEND, a multi-key DEL, FLUSHALL (after which more writes come), hundreds of keys
//! (so every core owns some) and a 1 MiB value. QEMU is then killed with SIGKILL (`qemu::Service::crash`: no shutdown),
//! the same image boots again, recovers every core's log, and every key must read back exactly as acknowledged, the
//! deleted and flushed ones absent.

use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use crate::{
    Result,
    e2e::{self, Tagged, pseudo_random},
    qemu::{self, NvmeDisk, QemuOptions, contains},
    redis::{Check, cli, cli_stdin, connect, exchange, resp},
};

/// QEMU's lifetime past the boot timeout, per boot.
const BUDGET: Duration = Duration::from_secs(120);
/// Keys written in one pipeline (over every core: 4 cores own none of 400 hashed keys with odds of (3/4)^400).
const SPREAD: usize = 400;
/// Keys written before FLUSHALL.
const FLUSHED: usize = 100;
/// The large value.
const BIG: usize = 1 << 20;
/// What the kernel prints when its key-value server listens (`kernel/src/net/echo.rs`).
const KV_LISTENING: &str = "kv: listening on ";
/// The kernel's line per core after its log was recovered (`kernel/src/kv/wal.rs`, `start`).
const RECOVERED: &str = "WAL recovered ";

/// What the check counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestartNumbers {
    /// Keys checked after the restart (present and absent).
    pub keys: usize,
    /// Records the second boot replayed, summed over the cores, and the cores that reported.
    pub replayed: u64,
    pub cores: usize,
    /// From the second boot's start to its marker.
    pub reboot: Duration,
}

/// The expected state: each key's value, or `None` for a key that must be absent.
type Model = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// This process's persistent image, deleted on drop.
struct Image(u32);

impl Drop for Image {
    fn drop(&mut self) {
        qemu::remove_persistent_nvme_image(self.0);
    }
}

/// Runs the check (module docs) on `image` (the release kernel).
pub fn run(image: &Path, boot_timeout: Duration, log: &Tagged) -> Result<RestartNumbers> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    qemu::create_persistent_nvme_image(n)?;
    let _image = Image(n);
    let base = QemuOptions { disk: NvmeDisk::Persistent(n), ..QemuOptions::default() };
    let lifetime = boot_timeout + BUDGET;

    let (first, _, port) = e2e::boot(image, base, boot_timeout, lifetime, log)?;
    let written = served(&first.output()).and_then(|()| write(port));
    let output = first.crash();
    let model = written.map_err(|e| {
        log.line("e2e: restart: first boot's QEMU output:");
        log.block(&output);
        format!("restart: writing: {e}")
    })?;
    if !contains(&output, b"kv: blank disk: formatting") {
        log.block(&output);
        return Err("restart: the first boot did not format its blank disk".into());
    }

    let start = Instant::now();
    let (second, _, port) = e2e::boot(image, base, boot_timeout, lifetime, log)?;
    let reboot = start.elapsed();
    let checked = served(&second.output()).and_then(|()| verify(port, &model));
    let output = second.stop();
    let fail = |e: String| -> Result<RestartNumbers> {
        log.line("e2e: restart: second boot's QEMU output:");
        log.block(&output);
        Err(format!("restart: {e}").into())
    };
    if let Err(e) = checked {
        return fail(e);
    }
    let (replayed, cores) = recovered(&String::from_utf8_lossy(&output));
    if cores != qemu::VM_SMP as usize || replayed == 0 {
        return fail(format!("{cores} cores reported a recovery, {replayed} records replayed"));
    }
    Ok(RestartNumbers { keys: model.len(), replayed, cores, reboot })
}

/// The key-value server listens (the kernel refuses to serve if its log could not start).
fn served(output: &[u8]) -> Check<()> {
    if contains(output, KV_LISTENING.as_bytes()) {
        Ok(())
    } else {
        Err("the key-value server is not listening (see `kv:` in the output)".to_owned())
    }
}

/// Records replayed per the second boot's log lines (`kv: CPU <c>: WAL recovered <n> records ...`), and how many cores
/// reported.
fn recovered(output: &str) -> (u64, usize) {
    let counts: Vec<u64> = output
        .lines()
        .filter_map(|l| l.split(RECOVERED).nth(1))
        .filter_map(|rest| rest.split(' ').next()?.parse().ok())
        .collect();
    (counts.iter().sum(), counts.len())
}

/// `redis-cli` with `args` must print `want`.
fn expect_cli(port: u16, args: &[&str], want: &str) -> Check<()> {
    let got = cli(port, args)?;
    if got == want { Ok(()) } else { Err(format!("redis-cli {args:?}: got {got:?}, expected {want:?}")) }
}

/// Sends `input` on one raw connection and expects exactly `want` back.
fn expect_raw(addr: SocketAddr, input: &[u8], want: &[u8]) -> Check<()> {
    let mut s = connect(addr)?;
    let got = exchange(&mut s, input, want.len())?;
    if got == want {
        Ok(())
    } else {
        let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(0);
        Err(format!("raw replies differ at byte {at} of {}", want.len()))
    }
}

/// The writes of the first boot (module docs); every one acknowledged. The state they leave.
fn write(port: u16) -> Check<Model> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut model = Model::new();
    let key = |s: &str| s.as_bytes().to_vec();
    // Written, then flushed.
    for i in 0..FLUSHED {
        model.insert(format!("gone:{i}").into_bytes(), None);
    }
    let input: Vec<u8> = (0..FLUSHED).flat_map(|i| resp(&[b"SET", format!("gone:{i}").as_bytes(), b"x"])).collect();
    expect_raw(addr, &input, &b"+OK\r\n".repeat(FLUSHED))?;
    expect_cli(port, &["FLUSHALL"], "OK")?;
    // Every write command, through redis-cli.
    for (args, want) in [
        (&["SET", "a", "1"][..], "OK"),
        (&["SET", "b", "x", "NX"], "OK"),
        (&["SET", "b", "y", "NX"], "(nil)"),
        (&["GETSET", "a", "2"], "\"1\""),
        (&["INCR", "n"], "(integer) 1"),
        (&["INCR", "n"], "(integer) 2"),
        (&["INCR", "n"], "(integer) 3"),
        (&["DECRBY", "n", "10"], "(integer) -7"),
        (&["APPEND", "s", "hello"], "(integer) 5"),
        (&["APPEND", "s", "world"], "(integer) 10"),
        (&["SET", "d1", "v"], "OK"),
        (&["SET", "d2", "v"], "OK"),
        (&["SET", "d3", "v"], "OK"),
        (&["DEL", "d1", "d2", "d3", "dmissing"], "(integer) 3"),
    ] {
        expect_cli(port, args, want)?;
    }
    for (k, v) in [("a", Some("2")), ("b", Some("x")), ("n", Some("-7")), ("s", Some("helloworld"))] {
        model.insert(key(k), v.map(key));
    }
    for k in ["d1", "d2", "d3", "dmissing"] {
        model.insert(key(k), None);
    }
    // Keys on every core in one pipeline, then one DEL over 50 of them (every core's).
    let value = |i: usize| format!("value:{i}:{}", "v".repeat(i % 97)).into_bytes();
    let input: Vec<u8> = (0..SPREAD).flat_map(|i| resp(&[b"SET", format!("r:{i}").as_bytes(), &value(i)])).collect();
    expect_raw(addr, &input, &b"+OK\r\n".repeat(SPREAD))?;
    let dels: Vec<Vec<u8>> = (0..50).map(|i| format!("r:{}", i * 7).into_bytes()).collect();
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    del.extend(dels.iter().map(Vec::as_slice));
    expect_raw(addr, &resp(&del), b":50\r\n")?;
    for i in 0..SPREAD {
        let v = if i % 7 == 0 && i / 7 < 50 { None } else { Some(value(i)) };
        model.insert(format!("r:{i}").into_bytes(), v);
    }
    // 1 MiB through redis-cli, then appended to.
    let mut big: Vec<u8> = pseudo_random(BIG, 0x6_2).into_iter().map(|b| b'a' + b % 26).collect();
    let out = cli_stdin(port, &["-x", "SET", "big"], &big)?;
    if out != b"OK\n" {
        return Err(format!("SET big printed {:?}", String::from_utf8_lossy(&out)));
    }
    expect_cli(port, &["APPEND", "big", "-tail"], &format!("(integer) {}", BIG + 5))?;
    big.extend_from_slice(b"-tail");
    model.insert(key("big"), Some(big));
    // The last acknowledged write.
    expect_cli(port, &["SET", "last", "1"], "OK")?;
    model.insert(key("last"), Some(key("1")));
    Ok(model)
}

/// Every key of `model` reads back as expected (one pipeline of GETs).
fn verify(port: u16, model: &Model) -> Check<()> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut input = Vec::new();
    let mut want = Vec::new();
    let mut ends = Vec::new();
    for (k, v) in model {
        input.extend(resp(&[b"GET", k]));
        match v {
            Some(v) => {
                want.extend(format!("${}\r\n", v.len()).into_bytes());
                want.extend_from_slice(v);
                want.extend_from_slice(b"\r\n");
            }
            None => want.extend_from_slice(b"$-1\r\n"),
        }
        ends.push((want.len(), k));
    }
    let mut s = connect(addr)?;
    let got = exchange(&mut s, &input, want.len())?;
    if got == want {
        return Ok(());
    }
    let at = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(0);
    let key = ends.iter().find(|(end, _)| *end > at).map_or("?".into(), |(_, k)| String::from_utf8_lossy(k));
    Err(format!("after the restart, key {key:?} reads differently (byte {at} of the replies)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_lines_are_summed_per_core() {
        let out = "[INFO] kv: CPU 0: WAL recovered 12 records in 3 batches in 4 ms; next sector 9, LSN 13\n\
                   [INFO] kv: CPU 1: WAL recovered 0 records in 0 batches in 1 ms; next sector 0, LSN 1\n\
                   noise\n";
        assert_eq!(recovered(out), (12, 2));
        assert_eq!(recovered(""), (0, 0));
        // The kernel's line has the words this parses.
        let kernel = std::fs::read_to_string(crate::workspace_root().join("kernel/src/kv/wal.rs")).unwrap();
        assert!(kernel.contains("\"kv: CPU {c}: WAL recovered {} records"));
        let echo = std::fs::read_to_string(crate::workspace_root().join("kernel/src/net/echo.rs")).unwrap();
        assert!(echo.contains(&format!("\"{KV_LISTENING}{{a}}")));
        // The DELs (r:0, r:7, ...) hit written keys.
        const { assert!(49 * 7 < SPREAD) };
    }
}
