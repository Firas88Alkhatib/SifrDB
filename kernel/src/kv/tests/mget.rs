//! In-QEMU tests of MGET (roadmap 8.1c): order and routes with the log on and off, replies cut at every byte, values
//! lent while they are overwritten, keys in tables, frozen and active stores, the budget of values read from tables,
//! errors, holds, connections that die (what a fan-out collected goes back, as KEYS), and turns for the other tasks.

use alloc::{format, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{
    MemPipe, YieldNow, bulk, cmd,
    hardening::Spinner,
    holds::{IO, OK, Remote, ask, del, drain_dead, fail_log, jobs_on, one_reply, set_all, until, wait_quiet},
    keys_of,
    lsm::{
        SMALL, flush_all, freeze_at_all, freeze_now_here, hold_compactions, kick_compactor, kick_flusher_here,
        lsm_info, wait_compactions, wake_readers,
    },
    mset::{hold_here, set_no_cache_here, unhold_here},
    setup,
    wal::{Client, NO_HANDLER, Session, info, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id, smp::call::MAX_CPUS},
    kv::{
        gather::{self, CAP, GATHER_CAP},
        jobs, lsm,
        server::{Conn, MAX_VALUE, Shared},
        wal::HOLD,
    },
    memory::{heap_live, heap_live_bytes},
    mesh::{self, Message},
    reactor::{self, block_on},
    run_on,
    time::{self, Duration},
};

/// Heap bytes of the cores in `cores`, once everything this core sent them (loans given back) was handled.
fn live(cores: &[usize]) -> Vec<u64> {
    for &c in cores.iter().filter(|&&c| c != get_cpu_id()) {
        block_on(reactor::request(c, Message::new(reactor::kinds::ECHO, 0))).expect("echo");
    }
    cores.iter().map(|&c| heap_live_bytes(c)).collect()
}

/// A connection dies while its fan-out (`input`, over every core) has the answers of cores 2 and up, and its part for
/// core 1 is unsent (core 1's one credit is with a GET that waits behind a hold): the unsent part is dropped, and the
/// parts that arrived give their loans back.
fn reset_with_a_part_unsent(input: &[u8]) {
    let cores = cpu_count();
    let (_, mut sh) = setup();
    sh.set_credit_max(1);
    let far: Vec<usize> = (2..cores).collect();
    let k = keys_of(1, 1, "mget-unsent-held").remove(0);
    let key: &[u8] = &k;
    // Nothing else runs on this heap: the first run is the warm-up of every buffer kept.
    let mut base = Vec::new();
    for round in 0..3 {
        let hold = run_on(1, hold_here, &key as *const &[u8] as usize).expect("run_on") as usize;
        let mut cl = vec![Client::small(cmd(&[b"GET", key]))];
        until(&mut cl, &mut sh, "core 1's credit taken", |_| jobs_on(1).registered == 2);
        let mut conn = Conn::new(cores);
        let mut pipe = MemPipe::new(1 << 16, 0);
        assert_eq!(pipe.feed(input), input.len());
        let deadline = time::now() + Duration::from_secs(10);
        block_on(async {
            loop {
                conn.poll(&mut pipe, &mut sh);
                if conn.queued() == 1 && conn.parts_held() == far.len() + 1 {
                    break;
                }
                assert!(
                    time::now() < deadline,
                    "the other cores' parts did not arrive: {} held, {} queued",
                    conn.parts_held(),
                    conn.queued()
                );
                YieldNow(false).await;
            }
        });
        assert_eq!(sh.credits_in_use(1), 1, "core 1's part went out: the test is vacuous");
        drain_dead(&mut conn, &mut sh);
        assert_eq!(conn.parts_held(), 0, "a dead connection keeps parts");
        run_on(1, unhold_here, hold).expect("run_on");
        until(&mut cl, &mut sh, "the GET", |cl| !cl[0].out.is_empty());
        let now = live(&far);
        if round == 0 {
            base = now;
        } else {
            assert_eq!(now, base, "round {round}: the parts that arrived were not given back");
        }
    }
    wait_quiet(&mut [], &mut sh);
}

fn keys_everywhere(n: usize, tag: &str) -> Vec<Vec<u8>> {
    (0..cpu_count()).flat_map(|c| keys_of(c, n, tag)).collect()
}

#[test_case]
fn mget_keys_reset_with_a_part_unsent_gives_the_others_back() {
    let k = keys_everywhere(40, "mget-keys-unsent");
    setup();
    set_all(&k, b"v");
    reset_with_a_part_unsent(&cmd(&[b"KEYS", b"*"]));
    ask(&del(&k), 1);
}

#[test_case]
fn mget_reset_with_a_part_unsent_gives_the_others_back() {
    let k = keys_everywhere(4, "mget-unsent");
    set_all(&k, &[b'v'; 1000]);
    reset_with_a_part_unsent(&mget(&k));
    ask(&del(&k), 1);
}

// ---------------------------------------------------------------------------------------------------------------------
// Helpers

const TABLE_IO: &[u8] = b"-ERR table read failed\r\n";
pub(super) const GATHER_OOM: &[u8] = b"-OOM too much memory in use for MGET replies\r\n";

const OOM: &[u8] = b"-OOM command not allowed when used memory > 'maxmemory'.\r\n";

/// The heap bytes of the block of a part of `n` keys whose copied values take at most 64 bytes a key: a head of two
/// words, then three words and those 64 bytes per key.
fn block(n: usize) -> usize {
    kvstore::heap_cost(kvstore::Value::footprint_of(16 + n * (24 + 64)))
}

/// The heap bytes of a value of `len` bytes read from a table.
fn copy(len: usize) -> usize {
    kvstore::heap_cost(kvstore::Value::footprint_of(len))
}

pub(super) fn mget(keys: &[Vec<u8>]) -> Vec<u8> {
    let mut args: Vec<&[u8]> = vec![b"MGET"];
    args.extend(keys.iter().map(Vec::as_slice));
    cmd(&args)
}

/// MGET's reply with these values.
pub(super) fn array<'a>(values: impl IntoIterator<Item = Option<&'a [u8]>>) -> Vec<u8> {
    let (mut n, mut body) = (0, Vec::new());
    for v in values {
        n += 1;
        body.extend(v.map_or(b"$-1\r\n".to_vec(), bulk));
    }
    [format!("*{n}\r\n").into_bytes(), body].concat()
}

/// A connection and what it wrote. Its pipe takes `cap` bytes per pass.
pub(super) struct Line {
    pub(super) conn: Conn,
    pub(super) pipe: MemPipe,
    pub(super) out: Vec<u8>,
}

impl Line {
    pub(super) fn new(cap: usize) -> Line {
        Line { conn: Conn::new(cpu_count()), pipe: MemPipe::new(1 << 16, cap), out: Vec::new() }
    }

    /// Feeds `input` and polls until `done`.
    pub(super) fn until(&mut self, sh: &mut Shared, input: &[u8], what: &str, done: impl Fn(&Line) -> bool) {
        let deadline = time::now() + Duration::from_secs(20);
        let mut fed = 0;
        block_on(async {
            loop {
                fed += self.pipe.feed(&input[fed..]);
                self.conn.poll(&mut self.pipe, sh);
                sh.flush_releases();
                self.out.append(&mut self.pipe.tx);
                if fed == input.len() && done(self) {
                    return;
                }
                assert!(time::now() < deadline, "mget: no {what}: {} bytes, {:?}", self.out.len(), head(&self.out));
                YieldNow(false).await;
            }
        });
    }

    /// Until it answered `want` (compared), and gave everything back.
    pub(super) fn answers(&mut self, sh: &mut Shared, input: &[u8], want: &[u8], what: &str) {
        self.until(sh, input, what, |l| l.out.len() >= want.len() || l.out.starts_with(b"-"));
        assert!(self.out == want, "{what}: got {:?}, want {:?}", head(&self.out), head(want));
        self.until(sh, b"", "releases", |l| l.conn.queued() == 0 && l.conn.parts_held() == 0);
        settle(sh);
    }
}

pub(super) fn head(o: &[u8]) -> alloc::string::String {
    alloc::string::String::from_utf8_lossy(&o[..o.len().min(200)]).into()
}

/// Every release sent and handled by its core.
fn settle(sh: &mut Shared) {
    until(&mut [], sh, "the releases", |_| true);
    while sh.pending_releases() > 0 {
        sh.flush_releases();
        block_on(YieldNow(false));
    }
    live(&(0..cpu_count()).collect::<Vec<_>>());
}

/// `n` passes of `l` and of this core's reactor (its mesh and tasks), whatever they do.
pub(super) fn passes(l: &mut Line, sh: &mut Shared, n: usize) {
    for _ in 0..n {
        block_on(YieldNow(false));
        l.until(sh, b"", "a pass", |_| true);
    }
}

/// `input` on a new connection of this core answers `want`.
pub(super) fn expect(input: &[u8], want: &[u8], what: &str) {
    Line::new(usize::MAX).answers(&mut Shared::new(), input, want, what);
}

pub(super) fn no_charge(what: &str) {
    for c in 0..cpu_count() {
        assert_eq!(gather::charged(c), 0, "{what}: core {c} keeps a charge");
    }
}

/// A core's budget, the default again on drop.
pub(super) struct Cap(usize);

impl Cap {
    pub(super) fn set(core: usize, bytes: usize) -> Cap {
        CAP[core].store(bytes, Ordering::SeqCst);
        Cap(core)
    }
}

impl Drop for Cap {
    fn drop(&mut self) {
        CAP[self.0].store(GATHER_CAP, Ordering::SeqCst);
    }
}

/// `len` bytes that differ by key and position.
fn val(tag: usize, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31) ^ (i >> 8) as u8 ^ tag as u8).collect()
}

/// Keys in an order that interleaves their owners.
fn interleaved(cores: &[usize], n: usize, tag: &str) -> Vec<Vec<u8>> {
    let per: Vec<_> = cores.iter().map(|&c| keys_of(c, n, tag)).collect();
    (0..n).flat_map(|i| per.iter().map(move |k| k[i].clone())).collect()
}

fn set_pairs(kv: &[(Vec<u8>, Vec<u8>)]) {
    let input: Vec<u8> = kv.iter().flat_map(|(k, v)| cmd(&[b"SET", k, v])).collect();
    expect(&input, &OK.repeat(kv.len()), "SETs");
}

/// This core only, one other core, every core.
fn routes() -> [(&'static str, Vec<usize>); 3] {
    [("local", vec![get_cpu_id()]), ("remote", vec![1]), ("all", (0..cpu_count()).collect())]
}

// ---------------------------------------------------------------------------------------------------------------------
// Replies and routes

/// Every route: the values in the order of the keys, whatever their owners; empty, copied and lent values (around
/// `COPY_MAX`), absent, deleted and repeated keys; through pipes that take one byte, a few, or all of it per pass. Then
/// as many keys as a request takes.
fn every_route(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let keys = interleaved(&on, 8, &format!("mget-{name}"));
        let lens = [0, 1, 255, 256, 257, 1500, 9];
        let kv: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.clone(), val(i, lens[i % lens.len()]))).collect();
        set_pairs(&kv);
        let (gone, kv) = kv.split_at(1);
        expect(&del(&[gone[0].0.clone()]), b":1\r\n", "DEL");
        let mut ask = vec![gone[0].0.clone()];
        let mut want = vec![None];
        for (i, (k, v)) in kv.iter().enumerate() {
            ask.push(k.clone());
            want.push(Some(&v[..]));
            if i % 3 == 0 {
                ask.push(kv[0].0.clone());
                want.push(Some(&kv[0].1[..]));
            }
        }
        for k in interleaved(&on, 1, &format!("mget-none-{name}")) {
            ask.push(k);
            want.push(None);
        }
        let (input, want) = (mget(&ask), array(want));
        for cap in [usize::MAX, 1, 7, 1000] {
            Line::new(cap).answers(&mut sh, &input, &want, &format!("{name}, {cap} bytes per pass"));
        }
        if log {
            on.iter().for_each(|&c| assert!(recover(c) > 0));
            expect(&input, &want, &format!("{name}, after a restart"));
        }
        let many: Vec<_> = (0..1023).map(|i| ask[i % ask.len()].clone()).collect();
        let value = |k: &Vec<u8>| kv.iter().find(|(n, _)| n == k).map(|(_, v)| &v[..]);
        expect(&mget(&many), &array(many.iter().map(value)), &format!("{name}, 1023 keys"));
    }
    wait_quiet(&mut [], &mut sh);
    no_charge("memtables only");
    ask(&cmd(&[b"FLUSHALL"]), 1);
}

#[test_case]
fn mget_every_route() {
    every_route(false);
}

#[test_case]
fn mget_every_route_with_the_log_and_a_restart() {
    every_route(true);
}

/// The largest value there is, lent, next to small ones.
#[test_case]
fn mget_the_largest_value() {
    let k = keys_of(1, 1, "mget-huge").remove(0);
    let small = keys_everywhere(1, "mget-huge-s");
    set_all(&small, b"s");
    let v = val(3, MAX_VALUE - 256);
    set_pairs(&[(k.clone(), v.clone())]);
    let ask_for = [&small[..1], core::slice::from_ref(&k), &small[1..]].concat();
    let want = array(ask_for.iter().map(|a| Some(if *a == k { &v[..] } else { b"s" })));
    drop(v);
    Line::new(1 << 16).answers(&mut Shared::new(), &mget(&ask_for), &want, "the largest value");
    ask(&del(&ask_for), 1);
}

/// Two MGETs of one owner each (their parts at once in the pipeline), a fan-out behind them and a GET, through a pipe
/// of three bytes per pass: every reply whole and in order.
#[test_case]
fn mget_pipelined_through_a_tiny_pipe() {
    setup();
    let mut sh = Shared::new();
    let sets: Vec<_> = routes().iter().map(|(n, on)| interleaved(on, 5, &format!("mget-pipe-{n}"))).collect();
    let kv: Vec<_> = sets.concat().into_iter().enumerate().map(|(i, k)| (k, val(i, 200 + 60 * (i % 3)))).collect();
    set_pairs(&kv);
    let value = |k: &Vec<u8>| kv.iter().find(|(n, _)| n == k).map(|(_, v)| &v[..]);
    let order = [1, 0, 2, 1, 2];
    let mut input: Vec<u8> = order.iter().flat_map(|&i| mget(&sets[i])).collect();
    let mut want: Vec<u8> = order.iter().flat_map(|&i| array(sets[i].iter().map(value))).collect();
    input.extend(cmd(&[b"GET", &kv[0].0]));
    want.extend(bulk(&kv[0].1));
    let mut l = Line::new(0);
    l.until(&mut sh, &input, "the replies waiting", |l| l.conn.queued() >= 3);
    l.pipe.tx_cap = 3;
    l.answers(&mut sh, b"", &want, "the pipeline");
    ask(&cmd(&[b"FLUSHALL"]), 1);
}

// ---------------------------------------------------------------------------------------------------------------------
// Loans

/// A reply that waits for its client while its keys are overwritten, appended to and deleted: the values as they were,
/// and once it is written nothing of them is left on any core.
#[test_case]
fn mget_lent_values_survive_writes_and_go_back() {
    setup();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let keys = interleaved(&on, 3, &format!("mget-lent-{name}"));
        let kv: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.clone(), val(i, 2000))).collect();
        let (input, want) = (mget(&keys), array(kv.iter().map(|(_, v)| Some(&v[..]))));
        let mut base = [0; MAX_CPUS];
        for round in 0..3 {
            set_pairs(&kv);
            let mut l = Line::new(0);
            let parts = if on.len() == 1 { 0 } else { on.len() };
            l.until(&mut sh, &input, "the parts", |l| l.conn.queued() == 1 && l.conn.parts_held() == parts);
            // One owner's part goes to the slot, not to the fan-out's parts: the echo behind the request brings it in.
            settle(&mut sh);
            l.until(&mut sh, b"", "the part", |_| true);
            let writes: Vec<u8> = keys
                .iter()
                .enumerate()
                .flat_map(
                    |(i, k)| if i % 2 == 0 { cmd(&[b"SET", k, &[b'n'; 1900]]) } else { cmd(&[b"APPEND", k, b"!"]) },
                )
                .collect();
            Line::new(usize::MAX).until(&mut sh, &writes, "the writes", |l| {
                l.out.windows(2).filter(|w| w == b"\r\n").count() == keys.len()
            });
            expect(&del(&keys), format!(":{}\r\n", keys.len()).as_bytes(), "DEL");
            l.pipe.tx_cap = 900;
            l.answers(&mut sh, b"", &want, name);
            drop(l);
            let now = live(&on);
            for (&c, now) in on.iter().zip(now) {
                if round == 0 {
                    base[c] = now;
                } else {
                    assert_eq!(now, base[c], "{name}, round {round}: core {c} keeps memory");
                }
            }
        }
    }
}

/// A connection that dies with its MGET's parts in flight, or in the middle of a reply: everything goes back.
#[test_case]
fn mget_reset_in_flight_and_mid_reply() {
    setup();
    let mut sh = Shared::new();
    let (keys, one) = (keys_everywhere(3, "mget-reset"), keys_of(1, 3, "mget-reset-one"));
    let input = [mget(&one), mget(&keys), mget(&keys)].concat();
    let others: Vec<_> = (1..cpu_count()).collect();
    let mut base = Vec::new();
    for round in 0..4 {
        // Nothing written, the first reply (one part, 9 KB) half written, the second one (a fan-out's).
        for wait in [0, 5000, 12_000] {
            set_all(&[&keys[..], &one].concat(), &[b'v'; 3000]);
            let mut l = Line::new(if wait == 0 { 0 } else { 1000 });
            l.until(&mut sh, &input, "the reply's start", |l| l.out.len() >= wait);
            assert!(l.conn.queued() >= 1 && l.out.len() < 18_000, "nothing left to give back: the test is vacuous");
            // The values live on only through the loans.
            ask(&del(&[&keys[..], &one].concat()), 1);
            drain_dead(&mut l.conn, &mut sh);
            assert_eq!((l.conn.queued(), l.conn.parts_held()), (0, 0));
        }
        let now = live(&others);
        if round == 0 {
            base = now;
        } else {
            assert_eq!(now, base, "round {round}: memory not given back");
        }
    }
    wait_quiet(&mut [], &mut sh);
}

// ---------------------------------------------------------------------------------------------------------------------
// Keys in tables

/// Keys in tables, in a frozen store and in the active one, deleted in each, absent and repeated, in one request.
#[test_case]
fn mget_from_tables_frozen_and_active_stores() {
    let _s = Session::start();
    freeze_at_all(1 << 20);
    let mut sh = Shared::new();
    let tag = |n: &str| format!("mget-mix-{n}");
    let len = |i: usize| [40, 300, 3000][i % 3];
    let mut asked = Vec::new();
    for (stage, step) in ["table", "frozen", "active"].iter().enumerate() {
        if stage == 1 {
            flush_all();
            lsm::FLUSH_HOLD[..cpu_count()].iter().for_each(|h| h.store(true, Ordering::SeqCst));
        }
        for (r, on) in routes() {
            let k = interleaved(&on, 4, &tag(r));
            // Key i % 4 is written up to stage i % 4, so each store has the newest version of some; stage 3 deletes.
            let kv: Vec<_> = k
                .iter()
                .enumerate()
                .filter(|(i, _)| (i / on.len()) % 4 >= stage)
                .map(|(i, k)| (k.clone(), val(i + 100 * stage, len(i))))
                .collect();
            set_pairs(&kv);
            if stage == 2 {
                let gone: Vec<_> = k.iter().skip(3 * on.len()).cloned().collect();
                expect(&del(&gone), format!(":{}\r\n", gone.len()).as_bytes(), step);
                asked.push((r, on.clone(), k));
            }
        }
        if stage == 1 {
            for c in 0..cpu_count() {
                run_on(c, freeze_now_here, 0).expect("run_on");
                assert_eq!(lsm_info(c).frozen, 1, "core {c}");
            }
        }
    }
    let check = |what: &str, sh: &mut Shared| {
        for (r, on, k) in &asked {
            let vals: Vec<_> = (0..k.len())
                .map(|i| (i / on.len(), i))
                .map(|(s, i)| (s < 3).then(|| val(i + 100 * s, len(i))))
                .collect();
            let none = interleaved(on, 2, "mget-mix-none");
            let ask_for = [&k[..], &none, k].concat();
            let want = vals.iter().map(Option::as_deref);
            let want = array(want.clone().chain(none.iter().map(|_| None)).chain(want));
            let before: u64 = on.iter().map(|&c| jobs_on(c).stats.reads).sum();
            Line::new(5000).answers(sh, &mget(&ask_for), &want, &format!("{r}, {what}"));
            assert!(on.iter().map(|&c| jobs_on(c).stats.reads).sum::<u64>() > before, "{r}, {what}: no table read");
        }
        no_charge(what);
    };
    check("a frozen store", &mut sh);
    lsm::FLUSH_HOLD[..cpu_count()].iter().for_each(|h| h.store(false, Ordering::SeqCst));
    flush_all();
    check("all in tables", &mut sh);
    (0..cpu_count()).for_each(|c| assert!(recover(c) < u64::MAX));
    check("after a restart", &mut sh);
    wait_quiet(&mut [], &mut sh);
}

/// A key found in a frozen store on the first look, whose flush ends while another key is read: it is read as well.
#[test_case]
fn mget_a_flush_ends_between_two_reads() {
    let _s = Session::start();
    let c = 1;
    run_on(c, set_no_cache_here, 0).expect("run_on");
    let k = keys_of(c, 3, "mget-flush");
    set_all(&k[1..], b"table");
    flush_all();
    lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
    set_all(&k[..1], &[b'f'; 700]);
    run_on(c, freeze_now_here, 0).expect("run_on");
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut l = Line::new(usize::MAX);
    l.until(&mut sh, &mget(&k), "the first read", |_| lsm::READ_PAUSED[c].load(Ordering::SeqCst));
    assert_eq!(lsm_info(c).frozen, 1);
    let read = lsm_info(c).stats.blocks_read;
    lsm::FLUSH_HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_flusher_here, 0).expect("run_on");
    until(&mut [], &mut sh, "the flush", |_| lsm_info(c).frozen == 0);
    assert!(l.out.is_empty() && lsm_info(c).stats.blocks_read == read, "the read did not wait");
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    let want = array([Some(&[b'f'; 700][..]), Some(b"table"), Some(b"table")]);
    l.answers(&mut sh, b"", &want, "after the flush");
    assert!(lsm_info(c).stats.blocks_read >= read + 3, "the flushed key was not read");
    no_charge("after the flush");
    wait_quiet(&mut [], &mut sh);
}

/// A cold key named many times is read and charged once; the charge stays while the reply waits for its client.
#[test_case]
fn mget_a_repeated_cold_key_is_read_and_charged_once() {
    let _s = Session::start();
    let c = 1;
    let k = keys_of(c, 1, "mget-repeat").remove(0);
    let v = val(1, 5000);
    set_pairs(&[(k.clone(), v.clone())]);
    flush_all();
    let cost = copy(v.len()) + block(200);
    let _cap = Cap::set(c, cost);
    let refused = gather::refused(c);
    let mut sh = Shared::new();
    let mut l = Line::new(0);
    let read = lsm_info(c).stats.blocks_read;
    l.until(&mut sh, &mget(&vec![k.clone(); 200]), "the charge", |_| gather::charged(c) == cost);
    until(&mut [], &mut sh, "the part", |_| jobs_on(c).jobs == 0);
    let blocks = lsm_info(c).stats.blocks_read - read;
    assert!(blocks <= 3, "{blocks} blocks read for one key");
    assert_eq!(gather::charged(c), cost, "a slow client keeps its charge");
    // The budget is taken: another cold read of this core is refused, and answered.
    expect(&mget(core::slice::from_ref(&k)), GATHER_OOM, "a second one");
    assert_eq!(gather::refused(c), refused + 1);
    l.pipe.tx_cap = 1 << 16;
    l.answers(&mut sh, b"", &array((0..200).map(|_| Some(&v[..]))), "200 times");
    no_charge("written");
    wait_quiet(&mut [], &mut sh);
}

/// Over the budget: the error is the whole reply, on every route, and every part (also those of the other cores) and
/// charge goes back; a request that fits is served after it.
#[test_case]
fn mget_over_the_budget() {
    let _s = Session::start();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let keys = interleaved(&on, 10, &format!("mget-cap-{name}"));
        let kv: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.clone(), val(i, 2000))).collect();
        set_pairs(&kv);
        flush_all();
        let c = on[on.len() - 1];
        let _cap = Cap::set(c, 9 * copy(2000) + block(9));
        let refused = gather::refused(c);
        for _ in 0..3 {
            expect(&mget(&keys), GATHER_OOM, name);
            no_charge(name);
        }
        assert_eq!(gather::refused(c), refused + 3);
        let fits = &kv[..9 * on.len()];
        let ask_for: Vec<_> = fits.iter().map(|(k, _)| k.clone()).collect();
        expect(&mget(&ask_for), &array(fits.iter().map(|(_, v)| Some(&v[..]))), name);
        no_charge(name);
    }
    wait_quiet(&mut [], &mut sh);
}

/// Parts made only from memory are charged for their blocks: one byte short of its block an MGET is refused, on every
/// route, and gives back what it lent and the other cores' parts; with that byte it is served, and charged until its
/// reply is written.
#[test_case]
fn mget_blocks_from_memory_are_charged() {
    setup();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let n = 20;
        let keys = interleaved(&on, n, &format!("mget-block-{name}"));
        let kv: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.clone(), val(i, [50, 900][i % 2]))).collect();
        set_pairs(&kv);
        let c = on[on.len() - 1];
        let (input, want) = (mget(&keys), array(kv.iter().map(|(_, v)| Some(&v[..]))));
        expect(&input, &want, name);
        let mut base = [0; MAX_CPUS];
        for round in 0..3 {
            let _cap = Cap::set(c, block(n) - 1);
            let refused = gather::refused(c);
            expect(&input, GATHER_OOM, name);
            assert_eq!(gather::refused(c), refused + 1, "{name}");
            no_charge(name);
            for (&c, now) in on.iter().zip(live(&on)) {
                assert!(round == 0 || now == base[c], "{name}, round {round}: core {c} keeps memory");
                base[c] = now;
            }
        }
        let _cap = Cap::set(c, block(n));
        let mut l = Line::new(0);
        l.until(&mut sh, &input, "the charge", |_| on.iter().all(|&c| gather::charged(c) == block(n)));
        l.pipe.tx_cap = usize::MAX;
        l.answers(&mut sh, b"", &want, name);
        no_charge(name);
        ask(&del(&keys), 1);
    }
    wait_quiet(&mut [], &mut sh);
}

/// A connection that dies while its values are read: the charge goes back.
#[test_case]
fn mget_reset_during_its_table_reads() {
    let _s = Session::start();
    let keys = keys_everywhere(4, "mget-reset-cold");
    set_all(&keys, &[b'c'; 1000]);
    flush_all();
    let c = 1;
    run_on(c, set_no_cache_here, 0).expect("run_on");
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut l = Line::new(usize::MAX);
    let input = mget(&keys);
    l.until(&mut sh, &input, "the reads", |l| {
        lsm::READ_PAUSED[c].load(Ordering::SeqCst) && l.conn.parts_held() == cpu_count() - 1
    });
    block_on(async {
        for _ in 0..50 {
            assert!(l.conn.drain(&mut sh), "ended with a part in flight");
            sh.flush_releases();
            YieldNow(false).await;
        }
    });
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    drain_dead(&mut l.conn, &mut sh);
    settle(&mut sh);
    no_charge("a dead connection");
    wait_quiet(&mut [], &mut sh);
}

/// Passes of core `c` that polled devices (the network's place) while `run`'s jobs were there.
pub(super) fn polls_during_jobs(c: usize, run: impl FnOnce()) -> u64 {
    static STOP: AtomicBool = AtomicBool::new(false);
    static STOPPED: AtomicBool = AtomicBool::new(false);
    /// Passes that polled devices, when a job was first and last seen.
    static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    async fn watch(_: usize) {
        while !STOP.load(Ordering::SeqCst) {
            if jobs::inspect().jobs > 0 {
                let polls = reactor::device_polls(get_cpu_id());
                SEEN[1].store(polls, Ordering::SeqCst);
                let _ = SEEN[0].compare_exchange(0, polls, Ordering::SeqCst, Ordering::SeqCst);
            }
            YieldNow(false).await;
        }
        STOPPED.store(true, Ordering::SeqCst);
    }
    STOP.store(false, Ordering::SeqCst);
    STOPPED.store(false, Ordering::SeqCst);
    SEEN.iter().for_each(|s| s.store(0, Ordering::SeqCst));
    reactor::spawn_on(c, watch, 0).expect("spawn_on");
    run();
    STOP.store(true, Ordering::SeqCst);
    until(&mut [], &mut Shared::new(), "the watcher's end", |_| STOPPED.load(Ordering::SeqCst));
    let [first, last] = SEEN.each_ref().map(|s| s.load(Ordering::SeqCst));
    assert!(first > 0, "no job was ever seen");
    last - first
}

/// All blocks in the cache: no read waits for the disk, and still the core goes round its loop, polling its devices
/// (the network's place) and its mesh, every 64 keys. Turns of other tasks would not show it: they come in the same
/// pass.
#[test_case]
fn mget_from_the_cache_lets_the_network_run() {
    let _s = Session::start();
    let c = 1;
    let keys = keys_of(c, 1000, "mget-cached");
    for chunk in keys.chunks(100) {
        set_all(chunk, &[b'c'; 100]);
    }
    flush_all();
    let (input, want) = (mget(&keys), array(keys.iter().map(|_| Some(&[b'c'; 100][..]))));
    expect(&input, &want, "cold");
    let read = lsm_info(c).stats.blocks_read;
    let polls = polls_during_jobs(c, || expect(&input, &want, "cached"));
    assert_eq!(lsm_info(c).stats.blocks_read, read, "a block was not cached: the test is vacuous");
    assert!(polls >= 1000 / 64 - 2, "the devices were polled {polls} times during 1000 cached reads");
}

// ---------------------------------------------------------------------------------------------------------------------
// Errors and order

/// A table read that fails: the error is the whole reply; what was read before is given back.
#[test_case]
fn mget_a_failed_table_read() {
    for (name, on) in routes() {
        let _s = Session::start();
        let c = on[on.len() - 1];
        on.iter().for_each(|&c| assert!(run_on(c, set_no_cache_here, 0).is_ok()));
        let mut keys = interleaved(&on, 2, &format!("mget-io-{name}"));
        set_all(&keys, b"small");
        // Read in several commands: the second fails (`PIECE_FAIL`), after the small ones were read.
        let big = keys_of(c, 1, "mget-io-big").remove(0);
        set_pairs(&[(big.clone(), val(7, 600 << 10))]);
        keys.push(big);
        flush_all();
        lsm::PIECE_FAIL[c].store(true, Ordering::SeqCst);
        expect(&mget(&keys), TABLE_IO, name);
        assert!(!lsm::PIECE_FAIL[c].load(Ordering::SeqCst), "{name}: the read did not fail");
        no_charge(name);
        let small = &keys[..keys.len() - 1];
        expect(&mget(small), &array(small.iter().map(|_| Some(&b"small"[..]))), name);
        wait_quiet(&mut [], &mut Shared::new());
    }
}

/// An MGET of a value whose record is not durable waits for it; the log fails: the error, nothing of the value, and
/// what the part lent goes back.
#[test_case]
fn mget_of_a_value_whose_log_fails() {
    for (name, on) in routes() {
        let _s = Session::start();
        let mut sh = Shared::new();
        let c = on[on.len() - 1];
        let keys = interleaved(&on, 2, &format!("mget-log-{name}"));
        set_all(&keys, &[b'o'; 800]);
        HOLD[c].store(true, Ordering::SeqCst);
        let logged = info(c).appended;
        let mut cl = vec![Client::small(cmd(&[b"SET", &keys[keys.len() - 1], &[b'n'; 900]]))];
        until(&mut cl, &mut sh, "the write in the log", |_| info(c).appended > logged);
        let mut l = Line::new(usize::MAX);
        let parts = if on.len() == 1 { 0 } else { on.len() - 1 };
        l.until(&mut sh, &mget(&keys), "the MGET waiting", |l| l.conn.queued() == 1 && l.conn.parts_held() >= parts);
        passes(&mut l, &mut sh, 20);
        assert!(l.out.is_empty(), "{name}: answered with a value that is not durable: {:?}", head(&l.out));
        fail_log(c);
        until(&mut cl, &mut sh, "the write's error", |cl| one_reply(&cl[0].out));
        l.answers(&mut sh, b"", IO, name);
        wait_quiet(&mut cl, &mut sh);
    }
}

/// An MGET with a key that another command holds waits for it, whatever the route, and sees what it left.
#[test_case]
fn mget_waits_behind_a_hold() {
    setup();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let c = on[on.len() - 1];
        let keys = interleaved(&on, 2, &format!("mget-hold-{name}"));
        set_all(&keys, b"v");
        let key: &[u8] = &keys[keys.len() - 1];
        let hold = run_on(c, hold_here, &key as *const &[u8] as usize).expect("run_on") as usize;
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &mget(&keys), "the part waiting", |_| jobs_on(c).registered == 2);
        passes(&mut l, &mut sh, 100);
        assert!(l.out.is_empty(), "{name}: answered under a hold");
        run_on(c, unhold_here, hold).expect("run_on");
        l.answers(&mut sh, b"", &array(keys.iter().map(|_| Some(&b"v"[..]))), name);
        ask(&del(&keys), 1);
    }
    wait_quiet(&mut [], &mut sh);
}

/// A part is atomic on its core: while core 2 sets two keys of core 1 together again and again (values that fill
/// memtables, so that flushes and table reads run too), no MGET sees them differ.
#[test_case]
fn mget_never_sees_half_of_an_mset_on_one_core() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let k = keys_of(1, 2, "mget-atomic");
    let v = |i: usize| val(i, 600 + i % 50);
    let msets = (0..300).map(|i| cmd(&[b"MSET", &k[0], &v(i), &k[1], &v(i)])).collect();
    set_all(&k, b"first");
    let w = Remote::start(2, msets);
    let mut sh = Shared::new();
    let (mut looks, mut seen) = (0, Vec::new());
    while !w.done() {
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &mget(&k), "a look", |l| super::lsm::parse_array(&l.out).is_some() || l.out.starts_with(b"-"));
        let got = super::lsm::parse_array(&l.out).unwrap_or_else(|| panic!("{:?}", head(&l.out)));
        assert!(got[0] == got[1], "look {looks}: {:?} and {:?}", head(&got[0]), head(&got[1]));
        looks += 1;
        if seen.last() != Some(&got[0]) {
            seen.push(got[0].clone());
        }
    }
    assert!(w.replies().iter().all(|r| r == OK));
    assert!(seen.len() > 10, "only {} states in {looks} looks", seen.len());
    wake_readers(1);
    wait_quiet(&mut [], &mut sh);
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer)

/// Polls `l` until its `queued` requests are answered, every part of them in.
fn all_in(l: &mut Line, sh: &mut Shared, input: &[u8], queued: usize) {
    let deadline = time::now() + Duration::from_secs(20);
    l.until(sh, input, "the request taken", |l| l.conn.queued() == queued);
    while (0..cpu_count()).any(|c| sh.credits_in_use(c) != 0) || jobs_on(get_cpu_id()).jobs > 0 {
        assert!(time::now() < deadline, "the parts did not arrive");
        passes(l, sh, 1);
    }
    // The answers taken, and what they let go.
    passes(l, sh, 1);
}

/// A reply of nil, empty, copied and lent values cut at every byte: the first pass takes exactly the bytes there is
/// room for, the next one a single byte, the last the rest. One part (local, remote) and gathered; KEYS likewise.
#[test_case]
fn mget_and_keys_replies_cut_at_every_byte() {
    setup();
    let mut sh = Shared::new();
    // Copied values cross the writer's 1 KiB buffer several times, between lent ones.
    let lens =
        [None, Some(0), Some(3), Some(256), Some(257), None, Some(0), Some(600), Some(250), Some(240), Some(255)];
    for (name, on) in routes() {
        let keys = interleaved(&on, 12usize.div_ceil(on.len()), &format!("mget-cut-{name}"));
        let vals: Vec<_> = (0..keys.len()).map(|i| lens[i % lens.len()].map(|n| val(i, n))).collect();
        let kv: Vec<_> = keys.iter().zip(&vals).filter_map(|(k, v)| Some((k.clone(), v.clone()?))).collect();
        set_pairs(&kv);
        let (input, want) = (mget(&keys), array(vals.iter().map(Option::as_deref)));
        assert!(want.len() > 1500, "too short to fill the writer's buffer");
        cut_everywhere(&mut sh, &input, &want, name);
        // The same order every time: nothing is written meanwhile.
        let names = cmd(&[b"KEYS", format!("mget-cut-{name}:*").as_bytes()]);
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &names, "KEYS", |l| super::lsm::parse_array(&l.out).is_some());
        assert_eq!(super::lsm::parse_array(&l.out).map(|k| k.len()), Some(kv.len()));
        cut_everywhere(&mut sh, &names, &l.out, &format!("KEYS, {name}"));
        ask(&del(&keys), 1);
    }
    wait_quiet(&mut [], &mut sh);
}

/// `input`'s reply `want`, cut at every byte (above).
fn cut_everywhere(sh: &mut Shared, input: &[u8], want: &[u8], name: &str) {
    let mut l = Line::new(0);
    for cut in 0..=want.len() {
        l.pipe.tx_cap = 0;
        all_in(&mut l, sh, input, 1);
        assert!(l.out.is_empty());
        for (cap, upto) in [(cut, cut), (1, cut + 1), (usize::MAX, want.len())] {
            if cap == 0 {
                continue;
            }
            // One `poll` retires twice, each up to the pipe's room: the bytes stay in the pipe until it is over.
            l.pipe.tx_cap = cap;
            l.until(sh, b"", "a pass", |_| true);
            assert_eq!(l.out.len(), upto.min(want.len()), "{name}, cut at {cut}: room for {cap}");
        }
        assert!(l.out == want, "{name}, cut at {cut}: {:?}", head(&l.out));
        assert_eq!((l.conn.queued(), l.conn.parts_held()), (0, 0), "{name}, cut at {cut}");
        l.out.clear();
    }
}

/// The release queue is full and its owner's ring too (core 1 spins): the replies that are written, one part or
/// gathered (MGET, KEYS), keep the parts that found no room and are not written twice, nothing behind them goes out;
/// a dead connection keeps its parts, and one with a failed part does not answer before it could give the others back.
/// Once core 1 runs again everything goes back.
#[test_case]
fn mget_and_keys_with_a_full_release_queue() {
    let _s = Session::start();
    let (cores, c, last) = (cpu_count(), 1, cpu_count() - 1);
    assert!(cores >= 4 && get_cpu_id() == 0);
    let fill = keys_of(c, 1, "mget-rqfill").remove(0);
    let (keys, one) = (keys_everywhere(3, "mget-rq"), keys_of(c, 3, "mget-rqone"));
    let cold = keys_of(last, 1, "mget-rqcold").remove(0);
    let v = val(9, 1000);
    set_all(&[&keys[..], &one, &[fill.clone(), cold.clone()]].concat(), &v);
    flush_all();
    run_on(last, set_no_cache_here, 0).expect("run_on");
    // In memory again, all but `cold`.
    set_all(&[&keys[..], &one, core::slice::from_ref(&fill)].concat(), &v);
    let ping = cmd(&[b"PING"]);
    let pong = b"+PONG\r\n";
    let reply = |n: usize| array((0..n).map(|_| Some(&v[..])));
    let mut base = Vec::new();
    for round in 0..3 {
        let mut sh = Shared::new();
        let mut fillers: Vec<Line> = (0..16).map(|_| Line::new(0)).collect();
        for l in &mut fillers {
            all_in(l, &mut sh, &cmd(&[b"GET", &fill]).repeat(16), 16);
        }
        let mut gathered = Line::new(0);
        all_in(&mut gathered, &mut sh, &[mget(&keys), ping.clone()].concat(), 1);
        let mut names = Line::new(0);
        all_in(&mut names, &mut sh, &[cmd(&[b"KEYS", b"mget-rq:*"]), ping.clone()].concat(), 1);
        let mut dead = Line::new(0);
        all_in(&mut dead, &mut sh, &mget(&keys), 1);
        let mut single = Line::new(0);
        all_in(&mut single, &mut sh, &[mget(&one), ping.clone()].concat(), 2);
        // Its last part waits in its table read, and is refused once it goes on.
        let _cap = Cap::set(last, 0);
        lsm::READ_PAUSE[last].store(true, Ordering::SeqCst);
        let mut failed = Line::new(usize::MAX);
        let input = mget(&[&keys[..], core::slice::from_ref(&cold)].concat());
        failed.until(&mut sh, &input, "all parts but one", |l| {
            lsm::READ_PAUSED[last].load(Ordering::SeqCst) && l.conn.parts_held() == cores - 1
        });
        let refused = gather::refused(last);
        assert_eq!(sh.pending_releases(), 0);

        let spinner = Spinner::start(c);
        let mut sent = 0;
        while mesh::send(c, Message::new(NO_HANDLER, 0)).is_ok() {
            sent += 1;
        }
        assert!(sent > 0);
        for l in &mut fillers {
            l.pipe.tx_cap = usize::MAX;
            passes(l, &mut sh, 1);
            assert!(l.out == bulk(&v).repeat(16));
        }
        assert_eq!(sh.pending_releases(), 256, "the queue is not full: the test is vacuous");
        // Core 0's own part goes back at once, core 1's finds no room, the ones after it wait with it.
        for (l, held, queued, what) in
            [(&mut gathered, cores - 1, 1, "MGET"), (&mut names, cores - 1, 1, "KEYS"), (&mut single, 0, 2, "one part")]
        {
            l.pipe.tx_cap = usize::MAX;
            passes(l, &mut sh, 1);
            let wrote = l.out.len();
            assert!(wrote > 0 && l.out.starts_with(b"*"), "{what}");
            passes(l, &mut sh, 30);
            assert_eq!(l.out.len(), wrote, "{what}: written on after its reply");
            assert!(l.conn.queued() >= queued, "{what}: retired without room");
            assert_eq!(l.conn.parts_held(), held, "{what}");
        }
        assert!(gathered.out == reply(keys.len()) && single.out == reply(one.len()));
        block_on(async {
            for _ in 0..30 {
                assert!(dead.conn.drain(&mut sh), "the dead connection ended with parts");
                YieldNow(false).await;
            }
        });
        assert_eq!(dead.conn.parts_held(), cores - 1);
        lsm::READ_PAUSE[last].store(false, Ordering::SeqCst);
        failed.until(&mut sh, b"", "the refusal", |_| gather::refused(last) == refused + 1);
        let deadline = time::now() + Duration::from_secs(20);
        while sh.credits_in_use(last) != 0 {
            assert!(time::now() < deadline, "the refusal did not arrive");
            passes(&mut failed, &mut sh, 1);
        }
        passes(&mut failed, &mut sh, 30);
        assert_eq!(
            (failed.out.len(), failed.conn.queued()),
            (0, 1),
            "answered with parts kept: {:?}",
            head(&failed.out)
        );
        assert_eq!(failed.conn.parts_held(), cores - 2);
        assert_eq!(sh.pending_releases(), 256);
        assert!(spinner.spinning(), "core 1 ran meanwhile");
        drop(spinner);

        drain_dead(&mut dead.conn, &mut sh);
        assert_eq!(dead.conn.parts_held(), 0);
        gathered.answers(&mut sh, b"", &[reply(keys.len()), pong.to_vec()].concat(), "MGET, then PING");
        single.answers(&mut sh, b"", &[reply(one.len()), pong.to_vec()].concat(), "one part, then PING");
        failed.answers(&mut sh, b"", GATHER_OOM, "the failed MGET");
        let whole = names.out.len() + pong.len();
        names.until(&mut sh, b"", "KEYS, then PING", |l| l.out.len() >= whole && l.conn.queued() == 0);
        assert!(names.out.starts_with(format!("*{}\r\n", keys.len()).as_bytes()) && names.out.ends_with(pong));
        assert_eq!((names.out.len(), names.conn.parts_held()), (whole, 0));
        for l in &mut fillers {
            l.until(&mut sh, b"", "the fillers' end", |l| l.conn.queued() == 0);
        }
        settle(&mut sh);
        no_charge("a full release queue");
        let now = live(&(1..cores).collect::<Vec<_>>());
        // The first round warms up what the cores keep (the readers' buffers).
        if round == 1 {
            base = now;
        } else if round == 2 {
            // The spinner's few bytes, allocated here, are freed on core 1; a lost part would add thousands.
            let spun = now[0].wrapping_sub(base[0]) as i64;
            assert!((-64..=0).contains(&spun) && now[1..] == base[1..], "memory not given back: {now:?}, was {base:?}");
        }
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// An allocation of a part's table reads fails, whichever: the list of mentions, the copy of a value (after another was
/// read and charged), the part's block. An error is the whole reply on every route, nothing stays charged or lent, and
/// the same request is served right after.
#[test_case]
fn mget_an_allocation_fails_during_its_table_reads() {
    use kvstore::value::HEADER;
    let _s = Session::start();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let c = on[on.len() - 1];
        let per = 7;
        let keys = interleaved(&on, per, &format!("mget-nomem-{name}"));
        // One length per key: each copy is an allocation size of its own.
        let kv: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.clone(), val(i, 1301 + 8 * i))).collect();
        set_pairs(&kv);
        flush_all();
        on.iter().for_each(|&c| assert!(run_on(c, set_no_cache_here, 0).is_ok()));
        let (input, want) = (mget(&keys), array(kv.iter().map(|(_, v)| Some(&v[..]))));
        expect(&input, &want, name);
        // The last key is core `c`'s.
        let copy = HEADER + kv[kv.len() - 1].1.len();
        // `Part::new`: a head of two words, then an item of three words and 64 bytes for copies per key.
        let block = HEADER + 16 + per * (24 + 64);
        let mentions = per * 16;
        for (what, size) in [("mentions", mentions), ("a copy", copy), ("the block", block)] {
            let mut base = Vec::new();
            for round in 0..3 {
                let before = heap_live::sizes_refused(c);
                heap_live::refuse_size(c, size);
                let mut l = Line::new(usize::MAX);
                l.until(&mut sh, &input, "an answer", |l| !l.out.is_empty());
                heap_live::refuse_size(c, 0);
                assert!(heap_live::sizes_refused(c) > before, "{name}, {what}: no allocation of {size} bytes failed");
                l.answers(&mut sh, b"", OOM, &format!("{name}, {what}"));
                drop(l);
                no_charge(what);
                let others: Vec<_> = on.iter().copied().filter(|&c| c != get_cpu_id()).collect();
                let now = live(&others);
                if round == 1 {
                    base = now;
                } else if round == 2 {
                    assert_eq!(now, base, "{name}, {what}: memory not given back");
                }
            }
            expect(&input, &want, &format!("{name}, after {what}"));
        }
    }
    no_charge("the end");
    wait_quiet(&mut [], &mut sh);
}

/// Values read from tables whose connection dies with the reply half written: the charge, still there while the reply
/// waited, goes back.
#[test_case]
fn mget_reset_mid_reply_gives_the_charge_back() {
    let _s = Session::start();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let keys = interleaved(&on, 3, &format!("mget-cold-reset-{name}"));
        set_all(&keys, &val(2, 2000));
        flush_all();
        let cost = 3 * copy(2000) + block(3);
        let mut l = Line::new(1000);
        l.until(&mut sh, &mget(&keys), "the reply's start", |l| l.out.len() >= 3000);
        assert!(l.conn.queued() == 1 && l.out.len() < keys.len() * 2000, "{name}: not in the middle of it");
        on.iter().for_each(|&c| assert_eq!(gather::charged(c), cost, "{name}: core {c}"));
        drain_dead(&mut l.conn, &mut sh);
        settle(&mut sh);
        no_charge(name);
    }
    wait_quiet(&mut [], &mut sh);
}

/// The log of the last owner fails while its part, with values read from tables and charged, waits for a record to be
/// durable (`reading` false), or is still in a table read (true): the error is the whole reply and the charge ends.
fn log_fails_under_a_charge(reading: bool) {
    for (name, on) in routes() {
        let _s = Session::start();
        let mut sh = Shared::new();
        let c = on[on.len() - 1];
        let mut keys = interleaved(&on, 2, &format!("mget-cold-log-{name}"));
        let v = val(4, 5000);
        set_all(&keys, &v);
        flush_all();
        // The first of core `c`'s two keys is in the block cache, the second one is not.
        let mine = keys[on.len() - 1].clone();
        expect(&cmd(&[b"GET", &mine]), &bulk(&v), "GET");
        let fresh = keys_of(c, 1, "mget-cold-log-new").remove(0);
        keys.push(fresh.clone());
        HOLD[c].store(true, Ordering::SeqCst);
        let logged = info(c).appended;
        let mut cl = vec![Client::small(cmd(&[b"SET", &fresh, b"not durable"]))];
        until(&mut cl, &mut sh, "the write in the log", |_| info(c).appended > logged);
        lsm::READ_PAUSE[c].store(reading, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        let charged = if reading { copy(v.len()) } else { 2 * copy(v.len()) + block(3) };
        l.until(&mut sh, &mget(&keys), "the charge", |_| {
            gather::charged(c) == charged && (!reading || lsm::READ_PAUSED[c].load(Ordering::SeqCst))
        });
        passes(&mut l, &mut sh, 20);
        assert!(l.out.is_empty(), "{name}: answered with a value that is not durable");
        fail_log(c);
        until(&mut cl, &mut sh, "the write's error", |cl| one_reply(&cl[0].out));
        assert_eq!(cl[0].out, IO);
        lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
        l.answers(&mut sh, b"", IO, name);
        no_charge(name);
        wait_quiet(&mut cl, &mut sh);
    }
}

#[test_case]
fn mget_a_failed_log_ends_the_charge_of_a_waiting_part() {
    log_fails_under_a_charge(false);
}

#[test_case]
fn mget_a_failed_log_ends_the_charge_of_a_part_in_its_reads() {
    log_fails_under_a_charge(true);
}

/// While a part waits in the table read of its first key, its core freezes and flushes a store and compacts every table
/// (the ones it reads from are replaced), and a SET, an APPEND and a DEL of its other keys come from other
/// connections: they wait, and every value is the one before them.
#[test_case]
fn mget_a_freeze_and_a_compaction_end_between_two_reads() {
    let _s = Session::start();
    freeze_at_all(1 << 20);
    hold_compactions();
    let c = 1;
    run_on(c, set_no_cache_here, 0).expect("run_on");
    let (k, other) = (keys_of(c, 5, "mget-compact"), keys_of(c, 1, "mget-compact-x"));
    // The newest version of each key in another table: 0 and 4 in the first, 1 to 3 in the second.
    set_all(&k, &val(1, 700));
    flush_all();
    set_all(&k[1..4], &val(2, 800));
    flush_all();
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut l = Line::new(usize::MAX);
    l.until(&mut sh, &mget(&k), "the first read", |_| lsm::READ_PAUSED[c].load(Ordering::SeqCst));
    let mut cl: Vec<_> = [cmd(&[b"SET", &k[1], b"new"]), cmd(&[b"APPEND", &k[2], b"+"]), cmd(&[b"DEL", &k[3]])]
        .into_iter()
        .map(Client::small)
        .collect();
    until(&mut cl, &mut sh, "the writes waiting", |_| jobs_on(c).registered == 4);
    let before = lsm_info(c);
    set_all(&other, &val(3, 900));
    flush_all();
    assert!(lsm_info(c).stats.flushes > before.stats.flushes, "nothing was flushed");
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, true);
    wait_compactions(c, before.stats.compactions);
    assert!(l.out.is_empty() && cl.iter().all(|c| c.out.is_empty()), "the read did not wait, or a write did not");
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    let (a, b) = (val(1, 700), val(2, 800));
    l.answers(&mut sh, b"", &array([&a, &b, &b, &b, &a].map(|v| Some(&v[..]))), "across the compaction");
    until(&mut cl, &mut sh, "the writes", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!([&cl[0].out[..], &cl[1].out, &cl[2].out], [&b"+OK\r\n"[..], b":801\r\n", b":1\r\n"]);
    let app = [&b[..], b"+"].concat();
    let want = array([Some(&a[..]), Some(b"new"), Some(&app), None, Some(&a)]);
    l.out.clear();
    l.answers(&mut sh, &mget(&k), &want, "after the writes");
    no_charge("after the compaction");
    wait_quiet(&mut [], &mut sh);
}

/// One connection's pipeline of random commands on a few keys (MGETs of one owner, which leave it parsing, of this core
/// and of every core, between SET, APPEND, DEL, MSET and GET of the same keys) answers as if run one by one; with one
/// credit per core and with all of them. `log`: with small memtables and no block cache, so that the MGETs read tables.
fn pipeline_against_a_model(log: bool) {
    let _s = log.then(Session::start);
    setup();
    if log {
        freeze_at_all(SMALL);
        (0..cpu_count()).for_each(|c| assert!(run_on(c, set_no_cache_here, 0).is_ok()));
    }
    let keys: Vec<Vec<Vec<u8>>> = (0..cpu_count()).map(|c| keys_of(c, 3, "mget-model")).collect();
    let mut model = alloc::collections::BTreeMap::<Vec<u8>, Vec<u8>>::new();
    let mut seed = 0x81c_u64;
    let mut below = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 20) as usize % n
    };
    let reads = |c: usize| if log { jobs_on(c).stats.reads } else { 0 };
    let read: u64 = (0..cpu_count()).map(reads).sum();
    for (credits, cap) in [(1, usize::MAX), (1, 900), (40, usize::MAX), (40, 900)] {
        let mut sh = Shared::new();
        sh.set_credit_max(credits);
        let (mut input, mut want) = (Vec::new(), Vec::new());
        let mut kinds = [0; 9];
        for n in 0..400 {
            let c = below(cpu_count());
            let k = keys[c][below(3)].clone();
            let v = val(n, [0, 3, 256, 257, 900][below(5)]);
            let kind = below(9);
            kinds[kind] += 1;
            match kind {
                0 | 1 => {
                    input.extend(cmd(&[b"SET", &k, &v]));
                    want.extend_from_slice(OK);
                    model.insert(k, v);
                }
                2 => {
                    input.extend(cmd(&[b"APPEND", &k, b"abc"]));
                    let v = model.entry(k).or_default();
                    v.extend_from_slice(b"abc");
                    want.extend(format!(":{}\r\n", v.len()).bytes());
                }
                3 => {
                    input.extend(cmd(&[b"DEL", &k]));
                    want.extend(format!(":{}\r\n", u8::from(model.remove(&k).is_some())).bytes());
                }
                4 => {
                    let all: Vec<_> = keys.iter().map(|k| k[n % 3].clone()).collect();
                    let args = all.iter().flat_map(|k| [&k[..], &v]);
                    input.extend(cmd(&core::iter::once(&b"MSET"[..]).chain(args).collect::<Vec<_>>()));
                    want.extend_from_slice(OK);
                    model.extend(all.into_iter().map(|k| (k, v.clone())));
                }
                5 => {
                    input.extend(cmd(&[b"GET", &k]));
                    want.extend(model.get(&k).map_or(b"$-1\r\n".to_vec(), |v| bulk(v)));
                }
                // One owner's keys twice as often as every core's.
                _ => {
                    let some: Vec<_> = (0..1 + below(9))
                        .map(|_| keys[if kind == 8 { below(cpu_count()) } else { c }][below(3)].clone())
                        .collect();
                    input.extend(mget(&some));
                    want.extend(array(some.iter().map(|k| model.get(k).map(|v| &v[..]))));
                }
            }
        }
        assert!(kinds.iter().all(|&n| n > 10), "{kinds:?}");
        let mut l = Line::new(cap);
        l.until(&mut sh, &input, "the pipeline", |l| l.out.len() >= want.len());
        let at = l.out.iter().zip(&want).position(|(a, b)| a != b);
        assert!(l.out == want, "log {log}, {credits} credits, {cap} per pass: differs at {at:?} of {}", want.len());
        l.until(&mut sh, b"", "releases", |l| l.conn.queued() == 0 && l.conn.parts_held() == 0);
        settle(&mut sh);
        no_charge("the pipeline");
        if log {
            flush_all();
        }
    }
    assert!(!log || (0..cpu_count()).map(reads).sum::<u64>() > read + 20, "hardly any table read");
    wait_quiet(&mut [], &mut Shared::new());
    ask(&cmd(&[b"FLUSHALL"]), 1);
}

#[test_case]
fn mget_pipeline_against_a_model() {
    pipeline_against_a_model(false);
}

#[test_case]
fn mget_pipeline_against_a_model_with_the_log() {
    pipeline_against_a_model(true);
}

/// No memory for a buffer of a table read: the copy of a cached value (`ReadBuf::hit`), or that of a block of several
/// pages (`ReadBuf::big`). An out-of-memory error, not a failed read, for GET and MGET, with nothing charged; the same
/// request is served right after.
#[test_case]
fn mget_and_get_without_memory_for_a_read_buffer() {
    let _s = Session::start();
    let mut sh = Shared::new();
    for (name, on) in routes() {
        let c = on[on.len() - 1];
        let keys = interleaved(&on, 2, &format!("mget-nomem-hit-{name}"));
        // Core `c`'s last value is one whose copy a reader does not keep room for (`READ_KEEP`): it asks each time.
        let len = |i: usize| if i == 2 * on.len() - 1 { 100_001 } else { 1001 + 8 * i };
        let kv: Vec<_> = keys.iter().enumerate().map(|(i, k)| (k.clone(), val(i, len(i)))).collect();
        set_pairs(&kv);
        let large = (keys_of(c, 1, &format!("mget-nomem-big-{name}")).remove(0), val(5, 600 << 10));
        set_pairs(core::slice::from_ref(&large));
        flush_all();
        // Its block is brought into the cache first.
        let hit = &kv[2 * on.len() - 1];
        expect(&cmd(&[b"GET", &hit.0]), &bulk(&hit.1), name);
        // The large value fills 150 pages, its block's own bytes one more.
        let cases = [
            ("a cached value", mget(&keys), array(kv.iter().map(|(_, v)| Some(&v[..]))), hit, hit.1.len()),
            ("a large block", mget(core::slice::from_ref(&large.0)), array([Some(&large.1[..])]), &large, 151 * 4096),
        ];
        for (what, input, want, one, size) in &cases {
            if *what == "a large block" {
                run_on(c, set_no_cache_here, 0).expect("run_on");
            }
            for (input, want) in [(&cmd(&[b"GET", &one.0]), &bulk(&one.1)), (input, want)] {
                let what = format!("{name}, {what}, {}", head(&input[..14]));
                let refused = heap_live::sizes_refused(c);
                heap_live::refuse_size(c, *size);
                let mut l = Line::new(usize::MAX);
                l.until(&mut sh, input, "an answer", |l| !l.out.is_empty());
                heap_live::refuse_size(c, 0);
                assert_eq!(heap_live::sizes_refused(c), refused + 1, "{what}");
                l.answers(&mut sh, b"", OOM, &what);
                no_charge(&what);
                expect(input, want, &what);
            }
        }
    }
    wait_quiet(&mut [], &mut sh);
}

/// Every job of this core is with a table read that waits: an MGET with no key here goes out all the same, one with a
/// key here (alone or with others) waits in its socket and is answered once jobs come free.
#[test_case]
fn mget_with_no_job_free_on_this_core() {
    let _s = Session::start();
    let me = get_cpu_id();
    let cold = keys_of(me, 1, "mget-nojob").remove(0);
    let far = interleaved(&[1, 2], 3, "mget-nojob-far");
    set_all(core::slice::from_ref(&cold), b"cold");
    flush_all();
    set_all(&far, b"far");
    let mut sh = Shared::new();
    lsm::READ_HOLD[me].store(true, Ordering::SeqCst);
    let gets = jobs::MAX_JOBS.div_ceil(16);
    let mut busy: Vec<Line> = (0..gets).map(|_| Line::new(usize::MAX)).collect();
    for l in &mut busy {
        l.until(&mut sh, &cmd(&[b"GET", &cold]).repeat(16), "the GETs parked", |l| l.conn.queued() == 16);
    }
    assert_eq!(jobs_on(me).jobs, jobs::MAX_JOBS, "a job is free: the test is vacuous");
    expect(&mget(&far), &array(far.iter().map(|_| Some(&b"far"[..]))), "no key here");
    let mixed = [core::slice::from_ref(&cold), &far].concat();
    let (mut here, mut both) = (Line::new(usize::MAX), Line::new(usize::MAX));
    here.until(&mut sh, &mget(core::slice::from_ref(&cold)), "a pass", |_| true);
    both.until(&mut sh, &mget(&mixed), "a pass", |_| true);
    passes(&mut here, &mut sh, 30);
    passes(&mut both, &mut sh, 30);
    assert!(here.out.is_empty() && both.out.is_empty(), "{:?}, {:?}", head(&here.out), head(&both.out));
    lsm::READ_HOLD[me].store(false, Ordering::SeqCst);
    wake_readers(me);
    for l in &mut busy {
        l.answers(&mut sh, b"", &bulk(b"cold").repeat(16), "the GETs");
    }
    here.answers(&mut sh, b"", &array([Some(&b"cold"[..])]), "a key here");
    let want = array(core::iter::once(&b"cold"[..]).chain(far.iter().map(|_| &b"far"[..])).map(Some));
    both.answers(&mut sh, b"", &want, "a key here and others");
    no_charge("no job free");
    wait_quiet(&mut [], &mut sh);
}
