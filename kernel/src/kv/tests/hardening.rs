//! Harder tests of the key-value server (roadmap 4.5): credits exhausted against a busy owner (requests wait and go
//! out later, in order; other connections' local keys keep going; a full reactor table is retried), fairness between
//! connections hammering one core, fan-out DEL/EXISTS interleaved with single-key commands, loans surviving writes
//! and giving their memory back (also when the connection dies mid-reply), a dead connection keeping its bytes until
//! its owners are done, a request split across the receive ring's end at every byte, and OOM on the connection's own
//! buffers.
//!
//! A *busy* owner is a core running a task that spins (`Spinner`): its loop polls no mesh, so requests to it wait.
//! Memory given back is measured with the heap's per-core live-byte counter (`memory::heap_live_bytes`, test builds):
//! an owner's values are allocated and freed on that owner, so its counter returns to the reading taken before.

use alloc::{format, string::String, vec, vec::Vec};
use core::{
    hint::spin_loop,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, Waker},
};

use super::{MemPipe, YieldNow, bulk, cmd, ends_with_n_replies, keys_of, serve, setup};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    kv::{
        executed, hasher,
        server::{ARENA, Conn, DEPTH, MAX_VALUE, Shared},
        with_store,
    },
    memory::{heap_live, heap_live_bytes},
    mesh::Message,
    reactor::{self, PENDING, Request, block_on, requests_in_flight},
    time::{self, Duration},
};

/// Cores told to stop spinning, and cores spinning now.
static STOP: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static SPINNING: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// Spins on core `cpu` (a task in its loop: no mesh poll meanwhile) until told to stop, 30 s at most.
async fn spin(cpu: usize) {
    let deadline = time::now() + Duration::from_secs(30);
    SPINNING[cpu].store(true, Ordering::Release);
    while !STOP[cpu].load(Ordering::Acquire) && time::now() < deadline {
        spin_loop();
    }
    SPINNING[cpu].store(false, Ordering::Release);
}

/// A core kept busy while this lives (stopped on drop).
pub(super) struct Spinner(usize);

impl Spinner {
    pub(super) fn start(cpu: usize) -> Spinner {
        assert_ne!(cpu, get_cpu_id());
        STOP[cpu].store(false, Ordering::Release);
        reactor::spawn_on(cpu, spin, cpu).expect("spawn the spinner");
        let deadline = time::now() + Duration::from_secs(5);
        while !SPINNING[cpu].load(Ordering::Acquire) {
            assert!(time::now() < deadline, "the spinner did not start on CPU {cpu}");
            spin_loop();
        }
        Spinner(cpu)
    }

    fn stop(&self) {
        STOP[self.0].store(true, Ordering::Release);
    }

    pub(super) fn spinning(&self) -> bool {
        SPINNING[self.0].load(Ordering::Acquire)
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
        let deadline = time::now() + Duration::from_secs(5);
        while self.spinning() && time::now() < deadline {
            spin_loop();
        }
    }
}

/// One client connection of a test: its pipe, its whole input and its output so far.
struct Client {
    conn: Conn,
    pipe: MemPipe,
    input: Vec<u8>,
    fed: usize,
    out: Vec<u8>,
    want: Vec<u8>,
}

impl Client {
    fn new(input: Vec<u8>, want: Vec<u8>) -> Client {
        Client {
            conn: Conn::new(cpu_count()),
            pipe: MemPipe::new(8192, usize::MAX),
            input,
            fed: 0,
            out: Vec::new(),
            want,
        }
    }

    fn done(&self) -> bool {
        self.out.len() >= self.want.len()
    }

    fn check(&self, name: &str) {
        assert!(
            self.out == self.want,
            "{name}: {} reply bytes, expected {}; first difference at {:?}",
            self.out.len(),
            self.want.len(),
            self.out.iter().zip(&self.want).position(|(a, b)| a != b)
        );
    }
}

/// One pass over every client, in order: feed, poll, collect; then the loans go back.
fn pass(clients: &mut [Client], sh: &mut Shared) {
    for c in clients.iter_mut() {
        c.fed += c.pipe.feed(&c.input[c.fed..]);
        c.conn.poll(&mut c.pipe, sh);
        c.out.append(&mut c.pipe.tx);
    }
    sh.flush_releases();
}

/// Passes (yielding to the reactor in between, so replies arrive) until `cond`, or panics after `secs`. Returns the
/// passes made.
async fn run_until(
    clients: &mut [Client],
    sh: &mut Shared,
    secs: u64,
    what: &str,
    mut cond: impl FnMut(&[Client], &Shared) -> bool,
) -> usize {
    let deadline = time::now() + Duration::from_secs(secs);
    let mut passes = 0;
    loop {
        pass(clients, sh);
        passes += 1;
        if cond(clients, sh) {
            return passes;
        }
        assert!(
            time::now() < deadline,
            "kv: {what} not reached after {secs} s; replies so far: {:?}",
            clients.iter().map(|c| c.out.len()).collect::<Vec<_>>()
        );
        YieldNow(false).await;
    }
}

/// The parts, concatenated.
fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// `n` INCRs over `keys` (round robin) and their exact replies.
fn incrs(keys: &[Vec<u8>], n: usize) -> (Vec<u8>, Vec<u8>) {
    let mut input = Vec::new();
    let mut want = Vec::new();
    let mut counts = vec![0i64; keys.len()];
    for i in 0..n {
        let k = i % keys.len();
        input.extend(cmd(&[b"INCR", &keys[k]]));
        counts[k] += 1;
        want.extend(format!(":{}\r\n", counts[k]).into_bytes());
    }
    (input, want)
}

fn poll_once(req: &mut Request) -> Poll<Result<Message, reactor::RequestError>> {
    let mut cx = Context::from_waker(Waker::noop());
    Pin::new(req).poll(&mut cx)
}

/// One ECHO round trip to `cpu`: everything this core sent there before (loans given back) has been handled.
fn sync_with(cpu: usize) {
    block_on(reactor::request(cpu, Message::new(reactor::kinds::ECHO, 0))).expect("echo");
}

fn flush_all() {
    let (mut conn, mut sh) = setup();
    serve(&mut conn, &mut sh, &mut MemPipe::new(4096, usize::MAX), &cmd(&[b"FLUSHALL"]), ends_with_n_replies(1));
}

/// Remote cores in order after this one.
fn others() -> Vec<usize> {
    let me = get_cpu_id();
    (1..cpu_count()).map(|i| (me + i) % cpu_count()).collect()
}

/// Credits exhausted against a busy owner: enough connections to take all of B's credits (each may hold only its
/// per-connection share) pipeline INCRs to core B (more slots than B's credits) while B spins. B's requests in flight
/// never exceed its credits; the rest wait. Meanwhile a fourth connection's commands on local keys and on core C's keys
/// complete. Then, with C busy too and the reactor's request table filled with ECHOs to C, a fifth connection's request
/// to core D finds the table full (`Busy`) and is retried later, in order. Once the spinners stop, every reply of every
/// connection is exact and in order: nothing lost or run twice.
#[test_case]
fn credits_exhausted_on_a_busy_core_wait_in_order_and_other_keys_go_on() {
    let (_, mut sh) = setup();
    assert!(cpu_count() >= 4, "needs 4 cores");
    let o = others();
    let (b, c, d) = (o[0], o[1], o[2]);
    let me = get_cpu_id();
    let credit_max = usize::from(sh.credit_max());
    assert_eq!(credit_max, (PENDING - 8) / (cpu_count() - 1), "the credit share changed: recheck this test");
    let per_conn = usize::from(sh.conn_credit_max()).min(DEPTH);
    let h = credit_max.div_ceil(per_conn) + 1;
    assert!(h * DEPTH > credit_max && (h - 1) * per_conn >= credit_max, "the hammers must exceed B's credits");
    let mut clients: Vec<Client> = (0..h)
        .map(|i| {
            let (input, want) = incrs(&keys_of(b, 3, &format!("cred{i}")), 120);
            Client::new(input, want)
        })
        .collect();
    // The fourth: local keys and core C's, interleaved.
    let local = keys_of(me, 4, "credl");
    let remote_c = keys_of(c, 4, "credc");
    let mixed: Vec<Vec<u8>> = local.iter().zip(&remote_c).flat_map(|(l, r)| [l.clone(), r.clone()]).collect();
    let (input, want) = incrs(&mixed, 200);
    clients.push(Client::new(input, want));
    let ran_c = executed(c);
    let spin_b = Spinner::start(b);
    block_on(async {
        run_until(&mut clients, &mut sh, 10, "the local/C connection done while B spins", |cl, sh| {
            cl[h].done() && usize::from(sh.credits_in_use(b)) == credit_max
        })
        .await;
        // Settle: nothing more goes to B, B answers nothing.
        for _ in 0..20 {
            pass(&mut clients, &mut sh);
            assert_eq!(usize::from(sh.credits_in_use(b)), credit_max, "B's requests in flight beyond its credits");
            assert_eq!(requests_in_flight(), credit_max, "the reactor table holds more than B's credits");
            YieldNow(false).await;
        }
    });
    assert!(spin_b.spinning(), "B stopped spinning early: the test proves nothing");
    let queued: usize = clients[..h].iter().map(|c| c.conn.queued()).sum();
    assert_eq!(queued, h * DEPTH, "every slot of the hammer pipelines is taken");
    assert!(clients[..h].iter().all(|c| c.out.is_empty()), "a reply came from a core that never ran");
    clients[h].check("local and C keys while B is busy");
    assert_eq!(executed(c) - ran_c, 100, "C ran its half of the fourth connection");

    // The reactor's table full: ECHOs to a second busy core take the entries B's credits leave.
    let spin_c = Spinner::start(c);
    let mut fillers: Vec<Request> = (0..PENDING - requests_in_flight())
        .map(|_| reactor::request(c, Message::new(reactor::kinds::ECHO, 0)))
        .collect();
    for f in fillers.iter_mut() {
        assert!(poll_once(f).is_pending());
        assert!(f.is_sent());
    }
    assert_eq!(requests_in_flight(), PENDING);
    let kd = &keys_of(d, 1, "credd")[0];
    let mut input = cmd(&[b"SET", kd, b"5"]);
    input.extend(cmd(&[b"PING"]));
    input.extend(cmd(&[b"INCR", kd]));
    input.extend(cmd(&[b"GET", kd]));
    input.extend(cmd(&[b"DEL", kd]));
    clients.push(Client::new(input, b"+OK\r\n+PONG\r\n:6\r\n$1\r\n6\r\n:1\r\n".to_vec()));
    let ran_d = executed(d);
    block_on(async {
        for _ in 0..20 {
            pass(&mut clients, &mut sh);
            YieldNow(false).await;
        }
    });
    assert!(clients[h + 1].out.is_empty(), "a request to D got an answer while the table was full");
    assert_eq!(sh.credits_in_use(d), 0, "a refused request kept its credit");
    assert_eq!(executed(d), ran_d, "D ran a request the full table refused");
    // C answers its fillers; the fifth connection's requests to D go out then, in order.
    spin_c.stop();
    block_on(async {
        let deadline = time::now() + Duration::from_secs(10);
        while !fillers.is_empty() {
            fillers.retain_mut(|f| match poll_once(f) {
                Poll::Ready(r) => {
                    r.expect("echo");
                    false
                }
                Poll::Pending => true,
            });
            assert!(time::now() < deadline, "the fillers were not answered");
            YieldNow(false).await;
        }
        run_until(&mut clients[h + 1..], &mut sh, 10, "the retried requests to D", |cl, _| cl[0].done()).await;
    });
    clients[h + 1].check("requests retried after a full table");
    assert!(spin_b.spinning(), "B stopped spinning early");
    spin_b.stop();
    block_on(run_until(&mut clients, &mut sh, 20, "all replies after B resumes", |cl, _| cl.iter().all(Client::done)));
    for (i, c) in clients.iter().enumerate() {
        c.check(&format!("connection {i}"));
    }
    assert_eq!(sh.credits_in_use(b) + sh.credits_in_use(c) + sh.credits_in_use(d), 0, "credits leaked");
    drop(spin_c);
    drop(spin_b);
    flush_all();
}

/// With one credit per core, every request to a core waits for the one before it: never more than one in flight
/// per core, and the replies of three pipelined connections over keys of every core (single-key commands and
/// multi-key EXISTS) are exact.
#[test_case]
fn one_credit_per_core_sends_each_request_in_order() {
    let (_, mut sh) = setup();
    sh.set_credit_max(1);
    let cores = cpu_count();
    let mut clients: Vec<Client> = (0..3)
        .map(|i| {
            let keys: Vec<Vec<u8>> = (0..cores).flat_map(|c| keys_of(c, 2, &format!("one{i}"))).collect();
            let mut input = Vec::new();
            let mut want = Vec::new();
            for round in 0..20 {
                for k in &keys {
                    input.extend(cmd(&[b"APPEND", k, b"ab"]));
                    want.extend(format!(":{}\r\n", 2 * (round + 1)).into_bytes());
                }
                let all: Vec<&[u8]> =
                    [&b"EXISTS"[..]].into_iter().chain(keys.iter().map(Vec::as_slice)).chain([&b"nokey"[..]]).collect();
                input.extend(cmd(&all));
                want.extend(format!(":{}\r\n", keys.len()).into_bytes());
                input.extend(cmd(&[b"STRLEN", &keys[round % keys.len()]]));
                want.extend(format!(":{}\r\n", 2 * (round + 1)).into_bytes());
            }
            Client::new(input, want)
        })
        .collect();
    let mut most_waiting = 0;
    block_on(run_until(&mut clients, &mut sh, 20, "one-credit pipelines", |cl, sh| {
        for dst in 0..cores {
            assert!(sh.credits_in_use(dst) <= 1, "{} requests in flight to core {dst}", sh.credits_in_use(dst));
        }
        assert!(requests_in_flight() < cores, "more requests in flight than remote cores");
        most_waiting = most_waiting.max(cl.iter().map(|c| c.conn.queued()).sum::<usize>());
        cl.iter().all(Client::done)
    }));
    for (i, c) in clients.iter().enumerate() {
        c.check(&format!("connection {i}"));
    }
    // At most cores - 1 in flight, so the rest of these slots waited (for a credit, or behind an unanswered head).
    assert!(most_waiting > 2 * cores, "the pipelines never queued past the credits: {most_waiting}");
    flush_all();
}

/// Fairness: three connections hammer core B with long pipelines (more slots than B's credits) and a fourth, polled
/// last, sends a short one to B: it must finish while the hammers are far from done (a fair share would finish it
/// after about as many of theirs as its own).
#[test_case]
fn a_connection_is_not_starved_by_others_hammering_its_core() {
    let (_, mut sh) = setup();
    let b = others()[0];
    let hammer = 3000;
    let mut clients: Vec<Client> = (0..3)
        .map(|i| {
            let (input, want) = incrs(&keys_of(b, 2, &format!("fair{i}")), hammer);
            Client::new(input, want)
        })
        .collect();
    let (input, want) = incrs(&keys_of(b, 2, "fairv"), 100);
    clients.push(Client::new(input, want));
    let line_count = |out: &[u8]| out.iter().filter(|&&b| b == b'\n').count();
    let mut hammered = 0;
    block_on(run_until(&mut clients, &mut sh, 30, "the short pipeline", |cl, _| {
        hammered = cl[..3].iter().map(|c| line_count(&c.out)).max().unwrap_or(0);
        cl[3].done()
    }));
    clients[3].check("the short pipeline");
    assert!(hammered < hammer / 2, "the short pipeline finished only after {hammered} of {hammer} hammer replies");
    block_on(run_until(&mut clients, &mut sh, 60, "the hammers", |cl, _| cl.iter().all(Client::done)));
    for (i, c) in clients.iter().enumerate() {
        c.check(&format!("connection {i}"));
    }
    flush_all();
}

/// Multi-key DEL/EXISTS spanning every core, DBSIZE and duplicate keys, interleaved with single-key commands on one
/// pipeline, with two credits per core and a second connection hammering one core: every count exact, in order.
#[test_case]
fn fan_out_interleaved_with_single_key_commands_keeps_order_and_counts() {
    let (_, mut sh) = setup();
    sh.set_credit_max(2);
    let cores = cpu_count();
    let a: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "fana").remove(0)).collect();
    let n: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "fann").remove(0)).collect();
    let evens: Vec<&[u8]> = a.iter().step_by(2).map(Vec::as_slice).collect();
    let with = |name: &'static [u8], keys: &[&[u8]]| -> Vec<u8> {
        let all: Vec<&[u8]> = [name].into_iter().chain(keys.iter().copied()).collect();
        cmd(&all)
    };
    let a_refs: Vec<&[u8]> = a.iter().map(Vec::as_slice).collect();
    let mut input = Vec::new();
    let mut want = Vec::new();
    for round in 0..10 {
        for k in &a {
            input.extend(cmd(&[b"SET", k, b"v"]));
            want.extend_from_slice(b"+OK\r\n");
        }
        let mut ex: Vec<&[u8]> = a_refs.clone();
        ex.push(b"fan:missing");
        ex.push(&a[0]);
        input.extend(with(b"EXISTS", &ex));
        want.extend(format!(":{}\r\n", cores + 1).into_bytes());
        for k in &n {
            input.extend(cmd(&[b"INCR", k]));
            want.extend(format!(":{}\r\n", round + 1).into_bytes());
        }
        let mut del: Vec<&[u8]> = evens.clone();
        del.push(b"fan:missing");
        input.extend(with(b"DEL", &del));
        want.extend(format!(":{}\r\n", evens.len()).into_bytes());
        input.extend(cmd(&[b"GET", &a[0]]));
        want.extend_from_slice(b"$-1\r\n");
        input.extend(cmd(&[b"GET", &a[cores - 1]]));
        want.extend_from_slice(if (cores - 1) % 2 == 0 { b"$-1\r\n" } else { b"$1\r\nv\r\n" });
        input.extend(with(b"EXISTS", &a_refs));
        want.extend(format!(":{}\r\n", cores - evens.len()).into_bytes());
        input.extend(cmd(&[b"DBSIZE"]));
        want.extend(format!(":{}\r\n", 2 * cores - evens.len()).into_bytes());
        // Every key twice: each deleted once.
        let mut twice = a_refs.clone();
        twice.extend(a_refs.iter().copied());
        input.extend(with(b"DEL", &twice));
        want.extend(format!(":{}\r\n", cores - evens.len()).into_bytes());
        input.extend(cmd(&[b"EXISTS", &a[1 % cores]]));
        want.extend_from_slice(b":0\r\n");
    }
    input.extend(cmd(&[b"FLUSHALL"]));
    want.extend_from_slice(b"+OK\r\n");
    input.extend(cmd(&[b"DBSIZE"]));
    want.extend_from_slice(b":0\r\n");
    // The hammer only reads (a missing key of one core), so DBSIZE stays exact.
    let hk = keys_of(others()[0], 1, "fanh").remove(0);
    let h_input: Vec<u8> = (0..400).flat_map(|_| cmd(&[b"GET", &hk])).collect();
    let h_want: Vec<u8> = (0..400).flat_map(|_| b"$-1\r\n".iter().copied()).collect();
    let mut clients = vec![Client::new(input, want), Client::new(h_input, h_want)];
    let fwd = sh.stats.forwarded;
    block_on(run_until(&mut clients, &mut sh, 20, "the fan-out pipeline", |cl, _| cl[0].done()));
    clients[0].check("fan-out pipeline");
    assert!(sh.stats.forwarded - fwd > 10 * cores as u64, "the fan-outs did not reach the other cores");
    block_on(run_until(&mut clients, &mut sh, 20, "the hammer", |cl, _| cl[1].done()));
    clients[1].check("hammer");
}

/// A program for `on_owner`: whose loans to count (the key and its hash).
struct Probe<'a> {
    hash: u64,
    key: &'a [u8],
}

/// On the key's owner: the loans of its value (`u64::MAX` if absent).
fn loans_here(probe: usize) -> u64 {
    // SAFETY: `probe` points to a `Probe` on the caller's stack, which waits in `run_on` until this returns.
    let p = unsafe { &*(probe as *const Probe<'_>) };
    with_store(|s| s.active().get(p.hash, p.key).map_or(u64::MAX, |v| v.loans() as u64)).unwrap_or(u64::MAX - 1)
}

fn loans_of(owner: usize, key: &[u8]) -> u64 {
    let probe = Probe { hash: hasher().hash(key), key };
    if owner == get_cpu_id() {
        loans_here(&probe as *const Probe<'_> as usize)
    } else {
        crate::run_on(owner, loans_here, &probe as *const Probe<'_> as usize).expect("run_on")
    }
}

/// Polls `conn` over `pipe` (input already in the ring) until `out` holds `len` bytes, without allocating (`out` and
/// the pipe's transmit side are reserved by the caller).
fn pump(conn: &mut Conn, sh: &mut Shared, pipe: &mut MemPipe, out: &mut Vec<u8>, len: usize) {
    block_on(pump_async(conn, sh, pipe, out, len));
}

/// `pump` inside a running `block_on`.
async fn pump_async(conn: &mut Conn, sh: &mut Shared, pipe: &mut MemPipe, out: &mut Vec<u8>, len: usize) {
    let deadline = time::now() + Duration::from_secs(10);
    while out.len() < len || sh.pending_releases() > 0 {
        conn.poll(pipe, sh);
        sh.flush_releases();
        out.extend_from_slice(&pipe.tx);
        pipe.tx.clear();
        assert!(time::now() < deadline, "kv: pump stuck at {} of {len} bytes", out.len());
        YieldNow(false).await;
    }
}

/// A value lent to the boot CPU (GET, and GETSET's old value) while its owner overwrites, appends to and deletes the
/// key: the held replies are the old bytes, the new value is visible to the next command, the in-table value's loan
/// count goes back to 0, and once the loans are given back the owner's heap is where it was (no value leaked), for a
/// key of another core and a local one.
#[test_case]
fn lent_values_survive_writes_and_are_freed_after() {
    let (_, mut sh) = setup();
    for owner in [others()[0], get_cpu_id()] {
        let k = keys_of(owner, 2, "loan");
        let old: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let mid: Vec<u8> = (0..700u32).map(|i| (i * 13 + 1) as u8).collect();
        let new: Vec<u8> = (0..900u32).map(|i| (i * 3 + 2) as u8).collect();
        let mut writer = Conn::new(cpu_count());
        let mut holder = Conn::new(cpu_count());
        let mut wpipe = MemPipe::new(16384, usize::MAX);
        let mut hpipe = MemPipe::new(16384, 0);
        let mut wout = Vec::with_capacity(1 << 16);
        let mut hout = Vec::with_capacity(1 << 16);
        wpipe.tx.reserve(1 << 16);
        hpipe.tx.reserve(1 << 16);
        // Warm up: the table and the key boxes exist once, so the baseline below holds no first-use allocation.
        let mut warm = Vec::new();
        for key in &k {
            warm.extend(cmd(&[b"SET", key, &old]));
            warm.extend(cmd(&[b"DEL", key]));
        }
        wpipe.feed(&warm);
        pump(&mut writer, &mut sh, &mut wpipe, &mut wout, 2 * 9);
        let script_hold = [cmd(&[b"GET", &k[0]]), cmd(&[b"GET", &k[0]]), cmd(&[b"GETSET", &k[1], &new])].concat();
        let script_set = [cmd(&[b"SET", &k[0], &old]), cmd(&[b"SET", &k[1], &old])].concat();
        let script_write = [
            cmd(&[b"SET", &k[0], &mid]),
            cmd(&[b"APPEND", &k[0], b"!"]),
            cmd(&[b"GET", &k[0]]),
            cmd(&[b"DEL", &k[0], &k[1]]),
        ]
        .concat();
        let mut want_write = b"+OK\r\n".to_vec();
        want_write.extend(format!(":{}\r\n", mid.len() + 1).into_bytes());
        want_write.extend(bulk(&cat(&[&mid, b"!"])));
        want_write.extend_from_slice(b":2\r\n");
        let want_hold = [bulk(&old), bulk(&old), bulk(&old)].concat();
        sync_with_if_remote(owner);
        wout.clear();
        let base = heap_live_bytes(owner);
        // The window: no allocation on `owner` but the values themselves (and none on the boot CPU but those of a
        // local owner).
        wpipe.feed(&script_set);
        pump(&mut writer, &mut sh, &mut wpipe, &mut wout, 10);
        hpipe.feed(&script_hold);
        let mut held = 0;
        block_on(async {
            let deadline = time::now() + Duration::from_secs(10);
            while holder.queued() < 3 || held < 2 {
                holder.poll(&mut hpipe, &mut sh);
                held = loans_of(owner, &k[0]);
                assert!(time::now() < deadline, "the GETs were not answered");
                YieldNow(false).await;
            }
        });
        assert_eq!(held, 2, "two GETs, two loans on the value");
        assert!(hpipe.tx.is_empty());
        wpipe.feed(&script_write);
        pump(&mut writer, &mut sh, &mut wpipe, &mut wout, 10 + want_write.len());
        // The held replies go out now: the old bytes.
        hpipe.tx_cap = usize::MAX;
        pump(&mut holder, &mut sh, &mut hpipe, &mut hout, want_hold.len());
        sync_with_if_remote(owner);
        let live = heap_live_bytes(owner);
        assert_eq!(&wout[10..], &want_write[..], "owner {owner}: the writer's replies");
        assert!(hout == want_hold, "owner {owner}: the held GET/GETSET replies are not the old value");
        assert_eq!(sh.pending_releases(), 0);
        assert_eq!(live.wrapping_sub(base) as i64, 0, "owner {owner}: heap bytes not given back after the loans");
    }
    flush_all();
}

fn sync_with_if_remote(owner: usize) {
    if owner != get_cpu_id() {
        sync_with(owner);
    }
}

/// A connection that dies (peer reset) while large replies are being streamed (the first one partly written) and
/// more lent replies wait behind it: every loan goes back, and once the keys are deleted the owners' heaps (another
/// core's and the boot CPU's) are where they were.
#[test_case]
fn a_reset_mid_reply_gives_every_loan_back() {
    let (_, mut sh) = setup();
    let me = get_cpu_id();
    let b = others()[0];
    let kb = keys_of(b, 1, "rstb").remove(0);
    let kl = keys_of(me, 1, "rstl").remove(0);
    let value: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let mut admin = Conn::new(cpu_count());
    let mut apipe = MemPipe::new(1 << 18, usize::MAX);
    apipe.tx.reserve(1 << 12);
    let mut aout = Vec::with_capacity(1 << 12);
    let mut conn = Conn::new(cpu_count());
    let mut pipe = MemPipe::new(1 << 16, 1024);
    pipe.tx.reserve(1 << 12);
    let mut out = Vec::with_capacity(1 << 20);
    let mut gets = Vec::new();
    for i in 0..DEPTH {
        gets.extend(cmd(&[b"GET", if i % 2 == 0 { &kb } else { &kl }]));
    }
    let set = [cmd(&[b"SET", &kb, &value]), cmd(&[b"SET", &kl, &value])].concat();
    let del = cmd(&[b"DEL", &kb, &kl]);
    // Warm up the tables and the admin connection.
    apipe.feed(&set);
    apipe.feed(&del);
    pump(&mut admin, &mut sh, &mut apipe, &mut aout, 14);
    aout.clear();
    sync_with(b);
    let (base_b, base_me) = (heap_live_bytes(b), heap_live_bytes(me));
    apipe.feed(&set);
    pump(&mut admin, &mut sh, &mut apipe, &mut aout, 10);
    pipe.feed(&gets);
    block_on(async {
        let deadline = time::now() + Duration::from_secs(10);
        // Until the first reply is partly out (and the second core answered).
        while out.len() < 3000 {
            conn.poll(&mut pipe, &mut sh);
            out.extend_from_slice(&pipe.tx);
            pipe.tx.clear();
            assert!(time::now() < deadline, "no reply bytes");
            YieldNow(false).await;
        }
        assert!(out.len() < value.len(), "the first reply went out whole: no reset mid-reply");
        assert!(conn.queued() > 1);
        // The keys go away: their values live on only through the loans.
        apipe.feed(&del);
        pump_async(&mut admin, &mut sh, &mut apipe, &mut aout, 14).await;
        // The peer resets.
        let deadline = time::now() + Duration::from_secs(10);
        while conn.drain(&mut sh) || sh.pending_releases() > 0 {
            sh.flush_releases();
            assert!(time::now() < deadline, "the dead connection did not drain");
            YieldNow(false).await;
        }
    });
    sync_with(b);
    let (live_b, live_me) = (heap_live_bytes(b), heap_live_bytes(me));
    assert_eq!(&aout[10..], b":2\r\n");
    assert_eq!(live_b.wrapping_sub(base_b) as i64, 0, "core {b}: lent values not freed after the reset");
    assert_eq!(live_me.wrapping_sub(base_me) as i64, 0, "boot CPU: lent values not freed after the reset");
    assert_eq!(conn.queued(), 0);
}

/// A connection that dies with requests in flight to a busy owner stays out of service (drain reports requests left)
/// until the owner has answered every one, so its receive buffer is not reused while the owner may still read it: the
/// owner's stored values are the bytes sent, though the buffer is overwritten right after the drain.
#[test_case]
fn a_dead_connection_keeps_its_bytes_until_its_owner_answered() {
    let (_, mut sh) = setup();
    let b = others()[0];
    let keys = keys_of(b, 10, "deadb");
    let values: Vec<Vec<u8>> = (0..10u8).map(|i| vec![b'a' + i; 200]).collect();
    let mut input = Vec::new();
    for (k, v) in keys.iter().zip(&values) {
        input.extend(cmd(&[b"SET", k, v]));
    }
    let mut conn = Conn::new(cpu_count());
    let mut pipe = MemPipe::new(8192, usize::MAX);
    assert_eq!(pipe.feed(&input), input.len());
    let spinner = Spinner::start(b);
    let mut held = 0;
    block_on(async {
        let deadline = time::now() + Duration::from_secs(5);
        while usize::from(sh.credits_in_use(b)) < keys.len() {
            conn.poll(&mut pipe, &mut sh);
            assert!(time::now() < deadline, "the SETs were not all sent");
            YieldNow(false).await;
        }
        // The peer resets now; B is still busy.
        let deadline = time::now() + Duration::from_secs(10);
        while conn.drain(&mut sh) {
            held += 1;
            if held == 50 {
                spinner.stop();
            }
            assert!(time::now() < deadline, "the dead connection did not drain");
            YieldNow(false).await;
        }
    });
    assert!(held >= 50, "drain said done after {held} passes while the owner had not run the requests");
    // The buffer is reused (a new connection's bytes).
    pipe.rx.clear();
    while pipe.rx.enqueue_slice(&[b'X'; 1024]) > 0 {}
    drop(spinner);
    let mut get = Vec::new();
    let mut want = Vec::new();
    for (k, v) in keys.iter().zip(&values) {
        get.extend(cmd(&[b"GET", k]));
        want.extend(bulk(v));
    }
    let (mut conn, mut sh) = setup();
    let out = serve(&mut conn, &mut sh, &mut MemPipe::new(8192, usize::MAX), &get, |o| o.len() >= want.len());
    assert!(out == want, "a value stored by the dead connection's owner is not the bytes sent");
    flush_all();
}

/// A request split by the receive ring's end at every byte (`s` bytes before the end, the rest at the start), after
/// a filler that leaves exactly that much room (blank lines, after a PING for even splits, so the split request also
/// waits for an earlier reply): a small multibulk APPEND, a small inline APPEND, and a ~3 KB SET followed by its GET,
/// on keys of another core. Each is linearized once and executed exactly once (APPEND's length counts every run).
#[test_case]
fn a_request_split_at_every_byte_across_the_ring_end() {
    let (mut conn, mut sh) = setup();
    let b = others()[0];
    let ring = 4096;
    let filler = |room: usize, ping: bool| -> (Vec<u8>, &'static [u8]) {
        if ping && room >= 6 {
            (cat(&[b"PING\r\n", &vec![b'\n'; room - 6]]), b"+PONG\r\n")
        } else {
            (vec![b'\n'; room], b"")
        }
    };
    let ka = keys_of(b, 2, "split");
    let mut total = 0;
    for (name, key, req) in [
        ("multibulk", &ka[0], cmd(&[b"APPEND", &ka[0], b"ab"])),
        ("inline", &ka[1], cat(&[b"APPEND ", &ka[1], b" ab\r\n"])),
    ] {
        for s in 1..req.len() {
            let (fill, pong) = filler(ring - s, s % 2 == 0);
            let before = sh.stats.linearized;
            let mut pipe = MemPipe::new(ring, usize::MAX);
            let input = [fill, req.clone()].concat();
            total += 2;
            let want = cat(&[pong, format!(":{total}\r\n").as_bytes()]);
            let out = serve(&mut conn, &mut sh, &mut pipe, &input, |o| o.len() >= want.len());
            assert!(out == want, "{name} split at {s}: {:?}", String::from_utf8_lossy(&out));
            assert_eq!(sh.stats.linearized, before + 1, "{name} split at {s}: not linearized once");
        }
        total = 0;
        let mut pipe = MemPipe::new(ring, usize::MAX);
        serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"DEL", key]), ends_with_n_replies(1));
    }
    let kb = &keys_of(b, 1, "splitbig")[0];
    let len = cmd(&[b"SET", kb, &[0u8; 3000]]).len();
    for s in 1..len {
        let value: Vec<u8> = (0..3000usize).map(|i| (i * 31 + s) as u8).collect();
        let req = cmd(&[b"SET", kb, &value]);
        let (fill, pong) = filler(ring - s, s % 2 == 0);
        let before = sh.stats.linearized;
        let mut pipe = MemPipe::new(ring, usize::MAX);
        let input = [fill, req, cmd(&[b"GET", kb])].concat();
        let want = cat(&[pong, b"+OK\r\n", &bulk(&value)]);
        let out = serve(&mut conn, &mut sh, &mut pipe, &input, |o| o.len() >= want.len());
        assert!(out == want, "3 KB SET split at {s}: {} bytes back", out.len());
        assert!(sh.stats.linearized > before, "3 KB SET split at {s}: not linearized");
    }
    assert_eq!(sh.pending_releases(), 0);
    flush_all();
}

/// Out of memory for the connection's own buffers (the heap hands out no 64 KiB block): an inline request that needs
/// the scratch buffer, and a request larger than the ring whose linearization buffer cannot grow, are each answered
/// `-OOM ...` and close the connection; nothing panics, and the server works again once memory is back.
#[test_case]
fn oom_on_the_connection_buffers_replies_oom_and_closes() {
    let (_, mut sh) = setup();
    let b = others()[0];
    let kb = keys_of(b, 1, "oomlin").remove(0);
    let big = cmd(&[b"SET", &kb, &vec![b'z'; 200_000]]);
    let inline = b"ECHO \"a\\x41b\"\r\n".to_vec();
    let mut scratch_conn = Conn::new(cpu_count());
    let mut lin_conn = Conn::new(cpu_count());
    let mut spipe = MemPipe::new(4096, usize::MAX);
    let mut lpipe = MemPipe::new(4096, usize::MAX);
    spipe.tx.reserve(4096);
    lpipe.tx.reserve(4096);
    let mut sout: Vec<u8> = Vec::with_capacity(4096);
    let mut lout: Vec<u8> = Vec::with_capacity(4096);
    const HOG: usize = 64 << 10;
    // This core's heap refuses new page runs: no block above 64 KiB can be had (the linearization buffer), and
    // 64 KiB blocks (the scratch buffer) only from the free units of its chunks, which are taken first; what its
    // spans already hold serves the rest (the request path itself does not allocate).
    // Room for the free units of every chunk the core holds (2048 blocks: 128 MiB).
    let mut hogs: Vec<Vec<u8>> = Vec::with_capacity(2048);
    let refusal = heap_live::refuse_pages();
    let mut sclose = false;
    let mut lclose = false;
    let mut lfed = 0;
    let exhausted = loop {
        let mut probe = Vec::<u8>::new();
        if probe.try_reserve_exact(HOG).is_err() {
            break true;
        }
        if hogs.len() == hogs.capacity() {
            break false;
        }
        hogs.push(probe);
    };
    if exhausted {
        spipe.feed(&inline);
        block_on(async {
            for _ in 0..100 {
                lfed += lpipe.feed(&big[lfed..]);
                scratch_conn.poll(&mut spipe, &mut sh);
                lin_conn.poll(&mut lpipe, &mut sh);
                sout.extend_from_slice(&spipe.tx);
                spipe.tx.clear();
                lout.extend_from_slice(&lpipe.tx);
                lpipe.tx.clear();
                sclose = scratch_conn.wants_close();
                lclose = lin_conn.wants_close();
                if sclose && lclose {
                    break;
                }
                YieldNow(false).await;
            }
        });
    }
    drop(refusal);
    drop(hogs);
    assert!(exhausted, "64 KiB blocks kept coming while pages were refused");
    let oom = cat(&[b"-", shard::command::ERR_OOM, b"\r\n"]);
    assert_eq!(String::from_utf8_lossy(&sout), String::from_utf8_lossy(&oom));
    assert!(sclose, "the scratch OOM did not close the connection");
    assert_eq!(String::from_utf8_lossy(&lout), String::from_utf8_lossy(&oom));
    assert!(lclose, "the linearization OOM did not close the connection");
    assert!(lfed < big.len(), "the whole request went in: the OOM came too late to mean anything");
    // Memory is back: the same requests work.
    let (mut conn, mut sh) = setup();
    let mut input = inline.clone();
    input.extend(&big);
    input.extend(cmd(&[b"STRLEN", &kb]));
    let out = serve(&mut conn, &mut sh, &mut MemPipe::new(4096, usize::MAX), &input, ends_with_n_replies(4));
    assert_eq!(out, b"$3\r\naAb\r\n+OK\r\n:200000\r\n");
    flush_all();
}

/// Polls `conn` (yielding in between) until `cond`, or panics after 10 s.
fn poll_until(conn: &mut Conn, sh: &mut Shared, pipe: &mut MemPipe, what: &str, cond: impl Fn(&Conn, &Shared) -> bool) {
    block_on(async {
        let deadline = time::now() + Duration::from_secs(10);
        while !cond(conn, sh) {
            conn.poll(pipe, sh);
            assert!(time::now() < deadline, "kv: {what} not reached");
            YieldNow(false).await;
        }
    });
}

/// Nothing a request lends points into the receive buffer: while the owner B is busy, every request to it (a SET
/// with an inline key, one with a 60-byte key, an APPEND, a large ECHO that waits behind them, a multi-key DEL
/// spanning every core) is already dequeued from the ring, and overwriting the ring changes nothing the owner reads.
#[test_case]
fn requests_lend_owned_copies_and_leave_the_ring_at_once() {
    let (mut conn, mut sh) = setup();
    let b = others()[0];
    let long_tag = "k".repeat(60);
    let kb = keys_of(b, 1, "ownb").remove(0);
    let kl = keys_of(b, 1, &long_tag).remove(0);
    assert!(kl.len() > crate::kv::INLINE_KEY);
    let all: Vec<Vec<u8>> = (0..cpu_count()).map(|c| keys_of(c, 1, "ownall").remove(0)).collect();
    let v1: Vec<u8> = (0..300u32).map(|i| (i * 7) as u8).collect();
    let v2 = vec![b'q'; 50];
    let echo = vec![b'e'; 1000];
    let mut input = cmd(&[b"SET", &kb, &v1]);
    input.extend(cmd(&[b"SET", &kl, &v2]));
    for k in &all {
        input.extend(cmd(&[b"SET", k, b"x"]));
    }
    input.extend(cmd(&[b"APPEND", &kl, b"tail"]));
    input.extend(cmd(&[b"ECHO", &echo]));
    // Last: a fan-out holds parsing until it is answered.
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    del.extend(all.iter().map(Vec::as_slice));
    input.extend(cmd(&del));
    let mut want = b"+OK\r\n+OK\r\n".to_vec();
    for _ in &all {
        want.extend_from_slice(b"+OK\r\n");
    }
    want.extend_from_slice(b":54\r\n");
    want.extend(bulk(&echo));
    want.extend(format!(":{}\r\n", all.len()).into_bytes());
    let mut pipe = MemPipe::new(16384, usize::MAX);
    assert_eq!(pipe.feed(&input), input.len());
    let spinner = Spinner::start(b);
    poll_until(&mut conn, &mut sh, &mut pipe, "every request parsed", |c, _| c.queued() == 5 + all.len());
    assert_eq!(pipe.rx.len(), 0, "parsed requests are still in the receive buffer");
    // A new segment lands where the requests were.
    pipe.rx.clear();
    while pipe.rx.enqueue_slice(&[b'X'; 1024]) > 0 {}
    pipe.rx.clear();
    assert!(spinner.spinning(), "B ran before the ring was overwritten: the test proves nothing");
    spinner.stop();
    let mut out = Vec::new();
    pump(&mut conn, &mut sh, &mut pipe, &mut out, want.len());
    assert!(out == want, "{:?}", String::from_utf8_lossy(&out));
    let get = [cmd(&[b"GET", &kb]), cmd(&[b"GET", &kl])].concat();
    let want = [bulk(&v1), bulk(&[&v2[..], b"tail"].concat())].concat();
    let out = serve(&mut conn, &mut sh, &mut MemPipe::new(4096, usize::MAX), &get, |o| o.len() >= want.len());
    assert!(out == want, "the owner stored other bytes than were sent");
    drop(spinner);
    flush_all();
}

/// A full arena holds requests back (they stay in the receive buffer) until earlier ones retire, in order: 3 KB SETs
/// to a busy owner fill the 32 KiB arena before the slots run out; everything completes exactly once B resumes. A
/// value larger than the arena (40 KB, from a 64 KiB ring) gets a block of its own.
#[test_case]
fn a_full_arena_holds_requests_back_and_large_ones_get_their_own_block() {
    let (mut conn, mut sh) = setup();
    let b = others()[0];
    let keys = keys_of(b, DEPTH, "arena");
    let values: Vec<Vec<u8>> = (0..DEPTH).map(|i| vec![b'a' + i as u8; 3000]).collect();
    const { assert!(DEPTH * 3000 > ARENA, "the SETs must not all fit the arena") };
    let mut input = Vec::new();
    for (k, v) in keys.iter().zip(&values) {
        input.extend(cmd(&[b"SET", k, v]));
    }
    let mut pipe = MemPipe::new(65536, usize::MAX);
    assert_eq!(pipe.feed(&input), input.len());
    let spinner = Spinner::start(b);
    // Each SET lends 3000 value bytes and its 16-byte record (+8 for alignment).
    let fit = ARENA / 3024;
    poll_until(&mut conn, &mut sh, &mut pipe, "the arena full", |c, _| c.queued() == fit);
    for _ in 0..20 {
        conn.poll(&mut pipe, &mut sh);
    }
    assert_eq!(conn.queued(), fit, "a request was taken without arena room");
    assert!(!pipe.rx.is_empty(), "the waiting requests left the receive buffer");
    spinner.stop();
    let mut out = Vec::new();
    pump(&mut conn, &mut sh, &mut pipe, &mut out, 5 * DEPTH);
    assert_eq!(out, b"+OK\r\n".repeat(DEPTH));
    let big = vec![b'B'; 40_000];
    let mut input = cmd(&[b"SET", &keys[0], &big]);
    input.extend(cmd(&[b"ECHO", &big]));
    let mut get = Vec::new();
    let mut want = b"+OK\r\n".to_vec();
    want.extend(bulk(&big));
    for (k, v) in keys.iter().zip(&values).skip(1) {
        get.extend(cmd(&[b"GET", k]));
        want.extend(bulk(v));
    }
    get.extend(cmd(&[b"GET", &keys[0]]));
    want.extend(bulk(&big));
    input.extend(get);
    let out = serve(&mut conn, &mut sh, &mut MemPipe::new(65536, usize::MAX), &input, |o| o.len() >= want.len());
    assert!(out == want, "{} bytes back, expected {}", out.len(), want.len());
    drop(spinner);
    flush_all();
}

/// A connection that dies with requests not yet sent (one credit, owner busy) sends none of them: only the one
/// already out runs, and the drain finishes once it is answered.
#[test_case]
fn a_dead_connection_sends_nothing_more() {
    let (mut conn, mut sh) = setup();
    sh.set_credit_max(1);
    let b = others()[0];
    let keys = keys_of(b, 5, "deadunsent");
    let mut input = Vec::new();
    for k in &keys {
        input.extend(cmd(&[b"SET", k, b"v"]));
    }
    let mut pipe = MemPipe::new(4096, usize::MAX);
    pipe.feed(&input);
    let spinner = Spinner::start(b);
    poll_until(&mut conn, &mut sh, &mut pipe, "all parsed, one sent", |c, sh| {
        c.queued() == keys.len() && sh.credits_in_use(b) == 1
    });
    let ran = executed(b);
    assert!(conn.drain(&mut sh));
    spinner.stop();
    block_on(async {
        let deadline = time::now() + Duration::from_secs(10);
        while conn.drain(&mut sh) {
            assert!(time::now() < deadline, "the dead connection did not drain");
            YieldNow(false).await;
        }
    });
    sync_with(b);
    assert_eq!(executed(b) - ran, 1, "a dead connection's unsent requests went out");
    assert_eq!(sh.credits_in_use(b), 0);
    let get: Vec<u8> = keys.iter().flat_map(|k| cmd(&[b"EXISTS", k])).collect();
    let (mut c2, mut sh2) = setup();
    let out = serve(&mut c2, &mut sh2, &mut MemPipe::new(4096, usize::MAX), &get, ends_with_n_replies(keys.len()));
    assert_eq!(out, b":1\r\n:0\r\n:0\r\n:0\r\n:0\r\n");
    drop(spinner);
    flush_all();
}

/// A value one byte over `MAX_VALUE` is refused at its `$` header, before any of it arrives: Redis's error, then the
/// connection closes. (The largest value itself round-trips in `cargo xtask e2e`: it needs two 8 MiB heap blocks.)
#[test_case]
fn a_value_over_the_limit_is_refused_at_its_header() {
    let (mut conn, mut sh) = setup();
    let header = format!("*3\r\n$3\r\nSET\r\n$1\r\nk\r\n${}\r\n", MAX_VALUE + 1);
    let out = serve(&mut conn, &mut sh, &mut MemPipe::new(4096, usize::MAX), header.as_bytes(), ends_with_n_replies(1));
    assert_eq!(String::from_utf8_lossy(&out), "-ERR Protocol error: invalid bulk length\r\n");
    assert!(conn.wants_close());
    let header = format!("*3\r\n$3\r\nSET\r\n$1\r\nk\r\n${MAX_VALUE}\r\n");
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    pipe.feed(header.as_bytes());
    for _ in 0..10 {
        conn.poll(&mut pipe, &mut sh);
    }
    assert!(pipe.tx.is_empty() && !conn.wants_close(), "the largest value's header was refused");
}

static CAP_BARRIER: crate::cpu::smp::barrier::SpinBarrier = crate::cpu::smp::barrier::SpinBarrier::new();

/// One core's part of the all-cores memory-cap test: fills its own store (keys of its own, values of 30 000 bytes, a
/// small heap class, and every eighth of 1 MiB, a page run) until a write is refused, checks the refusal came from the
/// cap (the entry would not have fit), then deletes everything it added. Returns the keys it stored.
fn fill_to_cap(_: usize) -> u64 {
    let me = get_cpu_id();
    assert!(CAP_BARRIER.wait(cpu_count(), Duration::from_secs(10)), "CPU {me}: the other cores never arrived");
    let small = vec![me as u8; 30_000];
    let big = vec![!(me as u8); 1 << 20];
    let key = |i: usize| format!("capfill:{me}:{i}");
    with_store(|m| {
        let s = m.active_mut();
        let start = s.used();
        let mut stored = 0;
        loop {
            let k = key(stored);
            let value = if stored % 8 == 7 { &big[..] } else { &small[..] };
            match s.set(hasher().hash(k.as_bytes()), k.as_bytes(), value, kvstore::Cond::Always) {
                Ok(_) => stored += 1,
                Err(e) => {
                    let cost = kvstore::entry_cost(k.len(), kvstore::Value::footprint_of(value.len()));
                    assert!(
                        s.used() + cost > s.cap(),
                        "CPU {me}: {e:?} at {} of {} bytes: the heap failed before the cap",
                        s.used(),
                        s.cap()
                    );
                    break;
                }
            }
        }
        for i in 0..stored {
            let k = key(i);
            assert!(s.del(hasher().hash(k.as_bytes()), k.as_bytes()), "CPU {me}: key {i} lost");
        }
        assert_eq!(s.used(), start, "CPU {me}: the store's charge did not come back");
        stored as u64
    })
    .expect("the store is up")
}

/// Every core fills its store to `MEMORY_CAP` at the same moment: the per-core heaps hold all of it (4 × 24 MiB, more
/// than the old shared 64 MiB heap), so every refusal is the cap's, never the heap's.
#[test_case]
fn every_core_reaches_its_memory_cap_at_once_without_heap_failure() {
    let mut cores = 0;
    let mut keys = 0;
    crate::run_on_all(fill_to_cap, 0, |_, stored| {
        cores += 1;
        keys += stored;
        // Not vacuous: each core stored page runs and small blocks (its refusal came within one entry of the cap).
        assert!(stored > 8, "only {stored} keys fit");
    })
    .expect("run_on_all");
    assert!(cores >= 2 && cores == cpu_count(), "{cores} cores took part");
    info!("kv: {cores} cores filled their stores to the cap at once ({keys} keys in all)");
}
