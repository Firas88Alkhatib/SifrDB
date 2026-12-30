//! In-QEMU tests of holds across cores (roadmap 8.1a, ADR 0012): a multi-key DEL and FLUSHALL walk their cores in
//! ascending order and hold each part until every part is applied and durable. A single-key command on a held key
//! waits for the release (b old then a new is allowed, a new then b old never happens); a part waits behind a table
//! read, a parked local write and a stalled remote request; FLUSHALL and a DEL racing each other end whole; holds at
//! their budget refuse parts (`Busy`, nothing changed) while other commands go on; a connection gone mid-walk and a
//! failed log (the owner's, the requester's) leave every sequencer idle; a part over more than four keys is not a
//! barrier; holds work with the log off; and walks from every core at once do not deadlock.
//!
//! Requesters on other cores run as tasks there ([`Remote`]: one command at a time, as a client that waits for each
//! reply); the boot CPU's connections run in `block_on` (`wal::drive`).

use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use kvstore::mem::MAX_FROZEN;

use super::{
    MemPipe, YieldNow, bulk, cmd, ends_with_n_replies, keys_of,
    lsm::{SMALL, flush_all, freeze_at_all, kick_flusher_here, lsm_info, value, wake_readers},
    serve, setup,
    wal::{Client, Session, big_set, drive, fill_ring_to_bsp, get, half_batch, info, jobs_stats, kick_here, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    kv::{
        Args, Op, Outcome, Ran, execute, hasher,
        jobs::{
            self, APPLIED_AT, APPLY_SEQ, HOLD_LIMIT, Hold, JobsInfo, Need, SeqKeys, UNHOLD_BATCH, hold_ran,
            reserve_hold,
        },
        lsm,
        server::{APPLY_GATE, Conn, MAX_VALUE, Shared, WALK_GATE},
        wal::{FAIL_NEXT, FULL, HOLD},
    },
    mesh::Message,
    reactor::{self, block_on},
    run_on,
    time::{self, Duration},
};

pub(super) const NIL: &[u8] = b"$-1\r\n";
pub(super) const OK: &[u8] = b"+OK\r\n";
pub(super) const IO: &[u8] = b"-ERR WAL I/O error: not durable\r\n";

pub(super) fn int(n: usize) -> Vec<u8> {
    format!(":{n}\r\n").into_bytes()
}

/// The integer of an integer reply.
fn parse_int(o: &[u8]) -> Option<i64> {
    let s = core::str::from_utf8(o).ok()?;
    s.strip_prefix(':')?.strip_suffix("\r\n")?.parse().ok()
}

/// One complete simple, error, integer or bulk reply.
pub(super) fn one_reply(o: &[u8]) -> bool {
    let Some(eol) = o.windows(2).position(|w| w == b"\r\n") else { return false };
    if o[0] != b'$' || o.starts_with(b"$-1") {
        return true;
    }
    let n: usize = core::str::from_utf8(&o[1..eol]).ok().and_then(|s| s.parse().ok()).expect("bulk length");
    o.len() >= eol + 2 + n + 2
}

/// Sends `input` on a fresh connection of this core and waits for `n` reply lines.
pub(super) fn ask(input: &[u8], n: usize) -> Vec<u8> {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, input, ends_with_n_replies(n))
}

/// `DEL` over `keys`.
pub(super) fn del(keys: &[Vec<u8>]) -> Vec<u8> {
    let mut args: Vec<&[u8]> = vec![b"DEL"];
    args.extend(keys.iter().map(Vec::as_slice));
    cmd(&args)
}

/// Sets every key to `v`.
pub(super) fn set_all(keys: &[Vec<u8>], v: &[u8]) {
    let input: Vec<u8> = keys.iter().flat_map(|k| cmd(&[b"SET", k, v])).collect();
    assert_eq!(ask(&input, keys.len()), OK.repeat(keys.len()));
}

/// Core `c`'s jobs.
pub(super) fn jobs_on(c: usize) -> JobsInfo {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `JobsInfo`, alive and not otherwise used until `run_on` returned.
        unsafe { *(arg as *mut JobsInfo) = jobs::inspect() };
        0
    }
    let mut out = JobsInfo::default();
    run_on(c, on, &mut out as *mut JobsInfo as usize).expect("run_on");
    out
}

/// Whether core `c` has no hold, no job, no remote answer waiting and an idle sequencer.
fn quiet(c: usize) -> bool {
    fn idle(_: usize) -> u64 {
        u64::from(jobs::idle())
    }
    let i = jobs_on(c);
    i.holds == 0 && i.jobs == 0 && i.answers == 0 && i.registered == 0 && run_on(c, idle, 0) == Ok(1)
}

/// Drives the clients until `done` holds (checked between rounds of passes); panics after 30 s with every core's jobs.
pub(super) fn until(clients: &mut [Client], sh: &mut Shared, what: &str, mut done: impl FnMut(&[Client]) -> bool) {
    let deadline = time::now() + Duration::from_secs(30);
    loop {
        drive(clients, sh, 20);
        if done(clients) {
            return;
        }
        if time::now() >= deadline {
            let jobs: Vec<JobsInfo> = (0..cpu_count()).map(jobs_on).collect();
            let outs: Vec<String> =
                clients.iter().map(|c| String::from_utf8_lossy(&c.out[..c.out.len().min(80)]).into()).collect();
            panic!("holds test: timed out waiting for {what}: replies {outs:?}, jobs {jobs:?}");
        }
    }
}

/// Waits until every core is [`quiet`] (driving the clients meanwhile).
pub(super) fn wait_quiet(clients: &mut [Client], sh: &mut Shared) {
    until(clients, sh, "every core's sequencer idle", |_| (0..cpu_count()).all(quiet));
}

/// No walk or apply gate on any core (also after a test that set one).
pub(super) fn open_gates() {
    for g in WALK_GATE[..cpu_count()].iter().chain(&APPLY_GATE[..cpu_count()]) {
        g.store(usize::MAX, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// A client on another core

/// A client connection run as a task on another core: its commands one at a time (each after the previous reply),
/// its replies kept until `done`.
pub(super) struct Remote {
    cmds: Vec<Vec<u8>>,
    replies: UnsafeCell<Vec<Vec<u8>>>,
    done: AtomicBool,
}

// SAFETY: `replies` is written only by the client's task, before it sets `done` (Release); the test reads it only
// after it saw `done` (Acquire). `cmds` is never written after `start`.
unsafe impl Sync for Remote {}

impl Remote {
    /// Starts the client on core `core` (leaked: a few bytes per test).
    pub(super) fn start(core: usize, cmds: Vec<Vec<u8>>) -> &'static Remote {
        let r: &'static Remote =
            Box::leak(Box::new(Remote { cmds, replies: UnsafeCell::new(Vec::new()), done: AtomicBool::new(false) }));
        reactor::spawn_on(core, remote_client, r as *const Remote as usize).expect("spawn_on");
        r
    }

    pub(super) fn done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Its replies, one per command (`-TIMEOUT` for one that never came, after 30 s).
    pub(super) fn replies(&self) -> &[Vec<u8>] {
        assert!(self.done(), "the remote client is still running");
        // SAFETY: `done` was seen set: the task wrote `replies` before and never touches it again.
        unsafe { &*self.replies.get() }
    }
}

/// The task of a [`Remote`] client (`arg`: the leaked `Remote`).
async fn remote_client(arg: usize) {
    // SAFETY: `arg` is a leaked `&'static Remote` (`Remote::start`).
    let r = unsafe { &*(arg as *const Remote) };
    // Boxed: the task slot holds only the future's small state.
    let mut conn = Box::new(Conn::new(cpu_count()));
    let mut sh = Box::new(Shared::new());
    let mut pipe = Box::new(MemPipe::new(4096, usize::MAX));
    let mut replies = Vec::with_capacity(r.cmds.len());
    let deadline = time::now() + Duration::from_secs(30);
    for c in &r.cmds {
        let (mut fed, mut out) = (0, Vec::new());
        loop {
            fed += pipe.feed(&c[fed..]);
            conn.poll(&mut *pipe, &mut sh);
            sh.flush_releases();
            out.append(&mut pipe.tx);
            if fed == c.len() && !out.is_empty() && one_reply(&out) {
                break;
            }
            if time::now() >= deadline {
                out.extend_from_slice(b"-TIMEOUT\r\n");
                break;
            }
            YieldNow(false).await;
        }
        replies.push(out);
    }
    while sh.pending_releases() > 0 && time::now() < deadline {
        sh.flush_releases();
        YieldNow(false).await;
    }
    // SAFETY: only this task touches `replies` until `done` is set (below).
    unsafe { *r.replies.get() = replies };
    r.done.store(true, Ordering::Release);
}

// ---------------------------------------------------------------------------------------------------------------------
// The order of a walk

/// A multi-key DEL and FLUSHALL apply their parts in ascending core order, from the boot CPU and from core 2 (the
/// requester's own core in its place), whatever the order of the keys in the command.
#[test_case]
fn holds_a_walk_visits_its_cores_in_ascending_order() {
    setup();
    let cores = cpu_count();
    assert!(cores >= 3, "needs 3 cores");
    // Listed from the highest core down: the order is the walk's, not the command's.
    let keys: Vec<Vec<u8>> = (0..cores).rev().map(|c| keys_of(c, 1, "hold-order").remove(0)).collect();
    let mut sh = Shared::new();
    for requester in [get_cpu_id(), 2] {
        for (what, input, want) in [("DEL", del(&keys), int(cores)), ("FLUSHALL", cmd(&[b"FLUSHALL"]), OK.to_vec())] {
            set_all(&keys, b"v");
            let before = APPLY_SEQ.load(Ordering::SeqCst);
            let got = if requester == get_cpu_id() {
                ask(&input, 1)
            } else {
                let r = Remote::start(requester, vec![input]);
                until(&mut [], &mut sh, "the remote walk", |_| r.done());
                r.replies()[0].clone()
            };
            assert_eq!(got, want, "{what} from core {requester}");
            let at: Vec<u64> = (0..cores).map(|c| APPLIED_AT[c].load(Ordering::SeqCst)).collect();
            assert!(at.iter().all(|&a| a > before), "{what} from core {requester}: a core not visited: {at:?}");
            assert!(at.windows(2).all(|w| w[0] < w[1]), "{what} from core {requester}: not ascending: {at:?}");
        }
    }
    wait_quiet(&mut [], &mut sh);
}

// ---------------------------------------------------------------------------------------------------------------------
// Single-key commands on held keys

/// A DEL over a (core 1) and b (the last core), its walk stopped after a's part: GET b answers the old value (b's
/// part has not run: b old before a new is allowed), GET a waits however long; once the walk goes on, the DEL and
/// GET a answer, and b is gone too (a new then b old never happens).
fn a_get_on_a_held_key_waits(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-get-a").remove(0);
    let kb = keys_of(cb, 1, "hold-get-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"old");
    WALK_GATE[me].store(cb, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "a's part held", |_| jobs_on(ca).holding == 1);
    cl.push(Client::small(cmd(&[b"GET", &kb])));
    until(&mut cl, &mut sh, "GET b", |cl| one_reply(&cl[1].out));
    assert_eq!(cl[1].out, bulk(b"old"), "b before its part");
    cl.push(Client::small(cmd(&[b"GET", &ka])));
    // Until the GET reached core 1 (a fixed number of passes is too few in a release build when core 1 sleeps).
    until(&mut cl, &mut sh, "GET a waiting on core 1", |cl| {
        assert!(cl[2].out.is_empty(), "GET a answered while a was held: {:?}", cl[2].out);
        jobs_on(ca).registered >= 2
    });
    drive(&mut cl, &mut sh, 300);
    assert!(cl[0].out.is_empty(), "the DEL answered before its walk ended: {:?}", cl[0].out);
    assert!(cl[2].out.is_empty(), "GET a answered while a was held: {:?}", cl[2].out);
    let i = jobs_on(ca);
    assert!(i.holding == 1 && i.registered >= 2, "the GET does not wait in a's sequencer: {i:?}");
    open_gates();
    until(&mut cl, &mut sh, "the DEL and GET a", |cl| one_reply(&cl[0].out) && one_reply(&cl[2].out));
    assert_eq!(cl[0].out, int(2));
    assert_eq!(cl[2].out, NIL, "GET a after the release");
    assert_eq!(get(&kb), NIL, "a new, then b old");
    wait_quiet(&mut cl, &mut sh);
}

#[test_case]
fn holds_a_get_on_a_held_key_waits_for_the_release() {
    a_get_on_a_held_key_waits(false);
}

#[test_case]
fn holds_a_get_on_a_held_key_waits_for_the_release_with_the_log() {
    a_get_on_a_held_key_waits(true);
}

/// A reader on core 2 reads a (core 1) then b (the last core), each after the other's reply, again and again while
/// the boot CPU deletes both: a reader that saw a deleted never sees b old.
fn readers_never_see_a_new_then_b_old(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let cores = cpu_count();
    let keys = [keys_of(1, 1, "hold-ab-a").remove(0), keys_of(cores - 1, 1, "hold-ab-b").remove(0)];
    let mut sh = Shared::new();
    let (mut straddled, mut pairs) = (0, 0);
    for round in 0..8u8 {
        let v = [b'v', b'0' + round];
        set_all(&keys, &v);
        let reads: Vec<Vec<u8>> = (0..40).flat_map(|_| [cmd(&[b"GET", &keys[0]]), cmd(&[b"GET", &keys[1]])]).collect();
        let r = Remote::start(2, reads);
        // Let the reader start, then delete while it reads.
        drive(&mut [], &mut sh, 5 + 10 * round as usize);
        let mut cl = vec![Client::small(del(&keys))];
        until(&mut cl, &mut sh, "the DEL and the reader", |cl| r.done() && one_reply(&cl[0].out));
        assert_eq!(cl[0].out, int(2), "round {round}");
        for (i, p) in r.replies().chunks(2).enumerate() {
            pairs += 1;
            assert!(p[0] == bulk(&v) || p[0] == NIL, "round {round} pair {i}: a = {:?}", p[0]);
            assert!(p[1] == bulk(&v) || p[1] == NIL, "round {round} pair {i}: b = {:?}", p[1]);
            assert!(p[0] != NIL || p[1] == NIL, "round {round} pair {i}: a deleted, then b old");
            if p[0] != NIL && p[1] == NIL {
                straddled += 1;
            }
        }
    }
    info!("holds: {pairs} read pairs, {straddled} saw b deleted and a not yet");
    wait_quiet(&mut [], &mut sh);
}

#[test_case]
fn holds_readers_never_see_a_new_then_b_old() {
    readers_never_see_a_new_then_b_old(false);
}

#[test_case]
fn holds_readers_never_see_a_new_then_b_old_with_the_log() {
    readers_never_see_a_new_then_b_old(true);
}

/// A part of six keys of core 1 (more than the four a sequencer slot once tracked) holds exactly them: a GET of
/// another key of core 1 answers at once, a GET of one of its keys waits for the release.
#[test_case]
fn holds_a_part_of_more_than_four_keys_is_not_a_barrier() {
    setup();
    let me = get_cpu_id();
    let c = 1;
    let mut keys = keys_of(c, 6, "hold-wide");
    let free = keys_of(c, 1, "hold-wide-free").remove(0);
    keys.push(keys_of(2, 1, "hold-wide-gate").remove(0));
    set_all(&keys, b"v");
    set_all(core::slice::from_ref(&free), b"f");
    WALK_GATE[me].store(2, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&keys))];
    until(&mut cl, &mut sh, "the part held", |_| jobs_on(c).holding == 1);
    cl.push(Client::small(cmd(&[b"GET", &free])));
    cl.push(Client::small(cmd(&[b"GET", &keys[3]])));
    until(&mut cl, &mut sh, "GET of a free key", |cl| one_reply(&cl[1].out));
    assert_eq!(cl[1].out, bulk(b"f"));
    drive(&mut cl, &mut sh, 200);
    assert!(cl[2].out.is_empty(), "GET of a held key answered: {:?}", cl[2].out);
    open_gates();
    until(&mut cl, &mut sh, "the DEL and the GET", |cl| one_reply(&cl[0].out) && one_reply(&cl[2].out));
    assert_eq!(cl[0].out, int(7));
    assert_eq!(cl[2].out, NIL);
    wait_quiet(&mut cl, &mut sh);
}

// ---------------------------------------------------------------------------------------------------------------------
// A part behind other work on its owner

/// A part on core 1 behind a GET of the same key waiting for its table read: it waits (the walk does not go past
/// it: the next core's key stays), then runs after the GET (which sees the old value).
#[test_case]
fn holds_a_part_waits_behind_a_deferred_read() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let c = 1;
    let ka = keys_of(c, 1, "hold-read-a").remove(0);
    let kb = keys_of(2, 1, "hold-read-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"old");
    flush_all();
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(cmd(&[b"GET", &ka]))];
    until(&mut cl, &mut sh, "the GET's table read", |_| jobs_on(c).jobs >= 1);
    cl.push(Client::small(del(&[ka.clone(), kb.clone()])));
    drive(&mut cl, &mut sh, 200);
    assert!(cl[0].out.is_empty() && cl[1].out.is_empty(), "answered with the readers held");
    assert_eq!(jobs_on(c).holding, 0, "the part ran ahead of the read");
    assert_eq!(get(&kb), bulk(b"old"), "the walk went past a part that waits");
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    until(&mut cl, &mut sh, "both replies", |cl| one_reply(&cl[0].out) && one_reply(&cl[1].out));
    assert_eq!(cl[0].out, bulk(b"old"));
    assert_eq!(cl[1].out, int(2));
    assert_eq!(get(&ka), NIL);
    assert_eq!(get(&kb), NIL);
    wait_quiet(&mut cl, &mut sh);
}

/// A part on core 1 arrives behind a remote write stalled there (its log batch full and held): it queues behind it
/// unexecuted, the walk does not go past it, and once the batch is written it runs after the stalled SET (the key
/// it set is deleted, counted).
#[test_case]
fn holds_a_part_queues_behind_a_stalled_request() {
    let _s = Session::start();
    let c = 1;
    let k = keys_of(c, 2, "hold-stall");
    let kz = keys_of(2, 1, "hold-stall-z").remove(0);
    set_all(core::slice::from_ref(&kz), b"z");
    HOLD[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(big_set(&k[0], 1))];
    until(&mut cl, &mut sh, "the first write held", |_| info(c).held == 1);
    cl.push(Client::new(big_set(&k[1], 2)));
    until(&mut cl, &mut sh, "the second write stalled", |_| info(c).stalled == 1);
    cl.push(Client::small(del(&[k[1].clone(), kz.clone()])));
    until(&mut cl, &mut sh, "the part queued behind it", |_| info(c).stalled == 2);
    drive(&mut cl, &mut sh, 200);
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered while the batch was held");
    assert_eq!(get(&kz), bulk(b"z"), "the walk went past a part that waits");
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!(cl[0].out, OK);
    assert_eq!(cl[1].out, OK);
    assert_eq!(cl[2].out, int(2), "the part ran before the SET it queued behind");
    assert_eq!(get(&k[1]), NIL);
    assert_eq!(get(&kz), NIL);
    wait_quiet(&mut cl, &mut sh);
}

/// A part from core 2 on a key of the boot CPU whose store is full (the flusher held): a local SET of that key is
/// parked (left in its socket), the part finds no room either and parks holding its keys; once the flusher runs,
/// both finish in one order or the other, consistently, and nothing stays held.
#[test_case]
fn holds_a_part_and_a_parked_local_write() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let a = keys_of(me, 1, "hold-park-a").remove(0);
    let b = keys_of(3, 1, "hold-park-b").remove(0);
    set_all(&[a.clone(), b.clone()], b"old");
    lsm::FLUSH_HOLD[me].store(true, Ordering::SeqCst);
    let fill = keys_of(me, 400, "hold-park-fill");
    let input: Vec<u8> = fill.iter().flat_map(|key| cmd(&[b"SET", key, &value(key, 0)])).collect();
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(input)];
    until(&mut cl, &mut sh, "writes parked", |_| {
        let i = lsm_info(me);
        i.stats.parked > 0 && i.frozen >= MAX_FROZEN
    });
    let parked = lsm_info(me).stats.parked;
    cl.push(Client::small(cmd(&[b"SET", &a, b"new"])));
    until(&mut cl, &mut sh, "the SET parked", |_| lsm_info(me).stats.parked > parked + 1);
    let r = Remote::start(2, vec![del(&[a.clone(), b.clone()])]);
    let parked_holds = jobs_stats(me).holds_parked;
    until(&mut cl, &mut sh, "the part parked", |_| jobs_stats(me).holds_parked > parked_holds || r.done());
    drive(&mut cl, &mut sh, 100);
    assert!(!r.done(), "the DEL answered with its part parked: {:?}", r.replies());
    assert!(cl[1].out.is_empty(), "the SET answered while parked");
    assert_eq!(get(&b), bulk(b"old"), "the walk went past a parked part");
    lsm::FLUSH_HOLD[me].store(false, Ordering::SeqCst);
    run_on(me, kick_flusher_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "the DEL and the SET", |cl| r.done() && one_reply(&cl[1].out));
    assert_eq!(r.replies()[0], int(2));
    assert_eq!(cl[1].out, OK);
    let after = get(&a);
    assert!(after == NIL || after == bulk(b"new"), "a = {after:?}");
    assert_eq!(get(&b), NIL);
    until(&mut cl, &mut sh, "the fill", |cl| cl[0].out.len() >= OK.len() * fill.len());
    assert_eq!(cl[0].out, OK.repeat(fill.len()));
    wait_quiet(&mut cl, &mut sh);
}

// ---------------------------------------------------------------------------------------------------------------------
// Races, budget, failures

/// FLUSHALL from another core racing a multi-key DEL over every core: both walk in the same order, so the DEL deletes
/// all its keys or none, and every key is gone after both. Some rounds force each order (one walk stopped after
/// core 0 until the other waits there), the rest race freely.
#[test_case]
fn holds_flushall_racing_a_multi_key_del() {
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let keys: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "hold-race").remove(0)).collect();
    let mut sh = Shared::new();
    let (mut none, mut all) = (0, 0);
    // The other walk waits on core 0 (registered behind the first one's hold).
    let waits_on_0 = || jobs_on(0).registered >= 2;
    for round in 0..12 {
        set_all(&keys, b"v");
        let fl = 1 + round % (cores - 1);
        let mut cl = Vec::new();
        let r = match round % 3 {
            // The DEL first: stopped after core 0 until the FLUSHALL waits there.
            0 => {
                WALK_GATE[me].store(1, Ordering::SeqCst);
                cl.push(Client::small(del(&keys)));
                until(&mut cl, &mut sh, "the DEL's part on core 0", |_| jobs_on(0).holding == 1);
                let r = Remote::start(fl, vec![cmd(&[b"FLUSHALL"])]);
                until(&mut cl, &mut sh, "the FLUSHALL behind it", |_| waits_on_0());
                open_gates();
                r
            }
            // The FLUSHALL first: stopped after core 0 until the DEL waits there.
            1 => {
                WALK_GATE[fl].store(1, Ordering::SeqCst);
                let r = Remote::start(fl, vec![cmd(&[b"FLUSHALL"])]);
                until(&mut cl, &mut sh, "the FLUSHALL's barrier on core 0", |_| jobs_on(0).holding == 1);
                cl.push(Client::small(del(&keys)));
                until(&mut cl, &mut sh, "the DEL behind it", |_| waits_on_0());
                open_gates();
                r
            }
            _ => {
                let r = Remote::start(fl, vec![cmd(&[b"FLUSHALL"])]);
                drive(&mut [], &mut sh, round % 4);
                cl.push(Client::small(del(&keys)));
                r
            }
        };
        until(&mut cl, &mut sh, "the DEL and the FLUSHALL", |cl| r.done() && one_reply(&cl[0].out));
        assert_eq!(r.replies()[0], OK, "round {round}");
        match parse_int(&cl[0].out) {
            Some(0) => none += 1,
            Some(n) if n == cores as i64 => all += 1,
            _ => panic!("round {round}: the DEL saw part of a FLUSHALL: {:?}", cl[0].out),
        }
        match round % 3 {
            0 => assert_eq!(cl[0].out, int(cores), "round {round}: the DEL went first"),
            1 => assert_eq!(cl[0].out, int(0), "round {round}: the FLUSHALL went first"),
            _ => {}
        }
        for k in &keys {
            assert_eq!(get(k), NIL, "round {round}");
        }
    }
    info!("holds: FLUSHALL first {none} times, the DEL first {all} times");
    wait_quiet(&mut [], &mut sh);
}

/// With core 1's holds at their limit (none free), a DEL's part there is refused (`Busy`, nothing changed) again and
/// again: its key stays, other commands on core 1 go on, the boot CPU's key the walk holds waits; once holds are free
/// the part runs and the DEL ends.
#[test_case]
fn holds_at_their_budget_refuse_parts_and_other_commands_go_on() {
    setup();
    let me = get_cpu_id();
    let c = 1;
    let kc = keys_of(c, 2, "hold-budget");
    let kl = keys_of(me, 1, "hold-budget-l").remove(0);
    set_all(&[kc[0].clone(), kl.clone()], b"v");
    set_all(&[kc[1].clone()], b"u");
    HOLD_LIMIT[c].store(0, Ordering::SeqCst);
    let busy = jobs_stats(c).holds_busy;
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[kl.clone(), kc[0].clone()]))];
    until(&mut cl, &mut sh, "the part refused", |_| jobs_stats(c).holds_busy > busy + 2);
    cl.push(Client::small(cmd(&[b"GET", &kc[1]])));
    cl.push(Client::small(cmd(&[b"GET", &kl])));
    until(&mut cl, &mut sh, "an unrelated GET", |cl| one_reply(&cl[1].out));
    assert_eq!(cl[1].out, bulk(b"u"));
    assert_eq!(get(&kc[0]), bulk(b"v"), "a refused part changed its key");
    drive(&mut cl, &mut sh, 100);
    assert!(cl[0].out.is_empty() && cl[2].out.is_empty(), "answered while the part was refused");
    assert_eq!(jobs_on(c).holds, 0);
    HOLD_LIMIT[c].store(usize::MAX, Ordering::SeqCst);
    until(&mut cl, &mut sh, "the DEL", |cl| one_reply(&cl[0].out) && one_reply(&cl[2].out));
    assert_eq!(cl[0].out, int(2));
    assert_eq!(cl[2].out, NIL);
    assert_eq!(get(&kc[0]), NIL);
    wait_quiet(&mut cl, &mut sh);
}

/// A connection gone with its walk stopped after core 1's part: the parts not sent are dropped, the holds taken are
/// released, every core's sequencer ends idle; the keys of the cores visited are deleted, the others stay.
#[test_case]
fn holds_a_connection_gone_mid_walk_releases_every_hold() {
    let (mut conn, mut sh) = setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let keys: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "hold-gone").remove(0)).collect();
    set_all(&keys, b"v");
    let released: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    WALK_GATE[me].store(2, Ordering::SeqCst);
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let input = del(&keys);
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        let mut fed = 0;
        // Until core 1's answer is in (its credit back): the walk then waits at the gate with nothing in flight.
        while jobs_on(1).holding == 0 || sh.credits_in_use(1) > 0 {
            assert!(time::now() < deadline, "core 1's part never held");
            fed += pipe.feed(&input[fed..]);
            conn.poll(&mut pipe, &mut sh);
            YieldNow(false).await;
        }
        while conn.drain(&mut sh) {
            assert!(time::now() < deadline, "the dead connection did not drain");
            YieldNow(false).await;
        }
        while sh.pending_releases() > 0 {
            sh.flush_releases();
            YieldNow(false).await;
        }
    });
    open_gates();
    assert!(pipe.tx.is_empty(), "a dead connection wrote");
    wait_quiet(&mut [], &mut sh);
    let now: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    assert_eq!(now - released, 2, "the holds of cores 0 and 1 were not released");
    for (c, k) in keys.iter().enumerate() {
        assert_eq!(get(k), if c < 2 { NIL.to_vec() } else { bulk(b"v") }, "core {c}");
    }
}

/// The log of a part's owner (core 1) fails while it holds: the hold is freed at once (`fail_holds`), the walk's
/// sync gets the error, the client gets it, its late release is stale, and every sequencer ends idle. After a
/// restart core 1's key is back; the last core's part, durable there, stays.
#[test_case]
fn holds_an_owner_log_failing_frees_its_holds() {
    let _s = Session::start();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let c = 1;
    let ka = keys_of(c, 1, "hold-ofail-a").remove(0);
    let kb = keys_of(cores - 1, 1, "hold-ofail-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"v");
    let before = jobs_stats(c);
    HOLD[c].store(true, Ordering::SeqCst);
    WALK_GATE[me].store(cores - 1, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "core 1's part held", |_| jobs_on(c).holding == 1);
    FAIL_NEXT[c].store(true, Ordering::SeqCst);
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "core 1's log failed", |_| info(c).failed && jobs_on(c).holding == 0);
    assert!(jobs_stats(c).holds_failed > before.holds_failed);
    open_gates();
    until(&mut cl, &mut sh, "the DEL", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, IO);
    wait_quiet(&mut cl, &mut sh);
    assert!(jobs_stats(c).stale_releases > before.stale_releases, "no stale release reached core 1");
    drop(cl);
    recover(c);
    assert_eq!(get(&ka), bulk(b"v"));
    assert_eq!(get(&kb), NIL);
}

/// The requester's own log fails while its walk waits for its own part to be durable (both parts applied and held):
/// the client gets the error, every hold ends, every sequencer ends idle. After a restart the requester's key is
/// back; core 1's part, durable there, stays.
#[test_case]
fn holds_the_requester_log_failing_ends_its_walk() {
    let _s = Session::start();
    let me = get_cpu_id();
    let kl = keys_of(me, 1, "hold-rfail-l").remove(0);
    let kr = keys_of(1, 1, "hold-rfail-r").remove(0);
    set_all(&[kl.clone(), kr.clone()], b"v");
    HOLD[me].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[kl.clone(), kr.clone()]))];
    until(&mut cl, &mut sh, "both parts held", |_| jobs_on(me).holding == 1 && jobs_on(1).holding == 1);
    drive(&mut cl, &mut sh, 50);
    assert!(cl[0].out.is_empty(), "answered before its own part was durable");
    FAIL_NEXT[me].store(true, Ordering::SeqCst);
    HOLD[me].store(false, Ordering::SeqCst);
    kick_here(0);
    until(&mut cl, &mut sh, "the DEL", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, IO);
    wait_quiet(&mut cl, &mut sh);
    drop(cl);
    recover(me);
    assert_eq!(get(&kl), bulk(b"v"));
    assert_eq!(get(&kr), NIL);
}

// ---------------------------------------------------------------------------------------------------------------------
// Stress

/// Walks from every core at once over shared keys of every core (multi-key DELs, SETs, a FLUSHALL now and then):
/// every client gets every reply (no deadlock), the counts are in range, and every sequencer ends idle.
fn walks_from_every_core(log: bool, rounds: usize) {
    let _s = log.then(Session::start);
    setup();
    let cores = cpu_count();
    let keys: Vec<Vec<u8>> = (0..cores).flat_map(|c| keys_of(c, 2, "hold-stress")).collect();
    let script = |who: usize| -> Vec<Vec<u8>> {
        let mut cmds = Vec::new();
        for i in 0..rounds {
            let k = &keys[(who + i) % keys.len()];
            cmds.push(cmd(&[b"SET", k, b"x"]));
            // Every client's DEL lists the keys in its own order.
            let mut ks = keys.clone();
            ks.rotate_left((who * 3 + i) % keys.len());
            cmds.push(del(&ks));
            if (i + who) % 7 == 0 {
                cmds.push(cmd(&[b"FLUSHALL"]));
            }
        }
        cmds
    };
    let remotes: Vec<&Remote> = (1..cores).map(|c| Remote::start(c, script(c))).collect();
    let mut sh = Shared::new();
    let local: Vec<Vec<u8>> = (0..2).map(|i| script(cores + i).concat()).collect();
    let want: Vec<usize> = (0..2).map(|i| script(cores + i).len()).collect();
    let mut cl: Vec<Client> = local.into_iter().map(Client::new).collect();
    until(&mut cl, &mut sh, "every client", |cl| {
        remotes.iter().all(|r| r.done())
            && cl.iter().zip(&want).all(|(c, &n)| c.out.windows(2).filter(|w| w == b"\r\n").count() >= n)
    });
    let check = |who: &str, reply: &[u8]| {
        let ok = reply == OK || parse_int(reply).is_some_and(|n| (0..=keys.len() as i64).contains(&n));
        assert!(ok, "{who}: {:?}", String::from_utf8_lossy(reply));
    };
    for (i, r) in remotes.iter().enumerate() {
        for reply in r.replies() {
            check(&format!("core {}", i + 1), reply);
        }
    }
    for (i, c) in cl.iter().enumerate() {
        for line in c.out.split_inclusive(|&b| b == b'\n') {
            check(&format!("boot CPU client {i}"), line);
        }
    }
    wait_quiet(&mut cl, &mut sh);
    let stats: Vec<jobs::JobStats> = (0..cores).map(jobs_stats).collect();
    info!("holds: stress over {cores} cores: {stats:?}");
    let _ = ask(&cmd(&[b"FLUSHALL"]), 1);
}

#[test_case]
fn holds_walks_from_every_core_do_not_deadlock() {
    walks_from_every_core(false, 60);
}

#[test_case]
fn holds_walks_from_every_core_do_not_deadlock_with_the_log() {
    walks_from_every_core(true, 20);
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): every path waits on a held key, durability before the release (a slow owner log, a full
// ring, a connection gone while syncing), a refused part ends the walk, stale releases, the budget at exactly full,
// two walks forced to meet.

/// A write stopped after core 1's part (a DEL over a of core 1 and b of the last core, or FLUSHALL): a GET of a from
/// core 1's own connection (the local path), a SET of a from core 2 (a remote request) and a GET of a from the boot
/// CPU all wait for the release, in arrival order behind it; a GET of b (its core not visited) answers the old value.
fn every_path_waits_on_a_held_key(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let (ca, cb) = (1, cores - 1);
    assert!(cb > 2, "needs 4 cores");
    let ka = keys_of(ca, 1, "hold-every-a").remove(0);
    let kb = keys_of(cb, 1, "hold-every-b").remove(0);
    let mut sh = Shared::new();
    for (what, write, want) in
        [("DEL", del(&[ka.clone(), kb.clone()]), int(2)), ("FLUSHALL", cmd(&[b"FLUSHALL"]), OK.to_vec())]
    {
        set_all(&[ka.clone(), kb.clone()], b"old");
        WALK_GATE[me].store(cb, Ordering::SeqCst);
        let mut cl = vec![Client::small(write)];
        until(&mut cl, &mut sh, "a's part held", |_| jobs_on(ca).holding == 1);
        assert_eq!(jobs_on(ca).registered, 1, "{what}");
        let local = Remote::start(ca, vec![cmd(&[b"GET", &ka])]);
        until(&mut cl, &mut sh, "core 1's GET waiting", |_| {
            assert!(!local.done(), "{what}: core 1's GET of a held key answered: {:?}", local.replies());
            jobs_on(ca).registered == 2
        });
        let remote = Remote::start(2, vec![cmd(&[b"SET", &ka, b"new"])]);
        until(&mut cl, &mut sh, "core 2's SET waiting", |_| {
            assert!(!remote.done(), "{what}: core 2's SET of a held key answered: {:?}", remote.replies());
            jobs_on(ca).registered == 3
        });
        cl.push(Client::small(cmd(&[b"GET", &ka])));
        until(&mut cl, &mut sh, "the boot CPU's GET waiting", |cl| {
            assert!(cl[1].out.is_empty(), "{what}: the boot CPU's GET of a held key answered: {:?}", cl[1].out);
            jobs_on(ca).registered == 4
        });
        let other = Remote::start(cb, vec![cmd(&[b"GET", &kb])]);
        until(&mut cl, &mut sh, "GET b", |_| other.done());
        assert_eq!(other.replies()[0], bulk(b"old"), "{what}: b before its part");
        drive(&mut cl, &mut sh, 300);
        assert!(!local.done() && !remote.done(), "{what}: a command on a held key ran");
        assert!(cl[0].out.is_empty() && cl[1].out.is_empty(), "{what}: answered while held: {:?}", cl[1].out);
        open_gates();
        until(&mut cl, &mut sh, "every reply", |cl| {
            local.done() && remote.done() && one_reply(&cl[0].out) && one_reply(&cl[1].out)
        });
        assert_eq!(cl[0].out, want, "{what}");
        assert_eq!(local.replies()[0], NIL, "{what}: core 1's GET ran before the write");
        assert_eq!(remote.replies()[0], OK, "{what}");
        assert_eq!(cl[1].out, bulk(b"new"), "{what}: the boot CPU's GET overtook the SET");
        assert_eq!(get(&kb), NIL, "{what}");
        wait_quiet(&mut cl, &mut sh);
    }
}

#[test_case]
fn holds_every_path_waits_on_a_held_key() {
    every_path_waits_on_a_held_key(false);
}

#[test_case]
fn holds_every_path_waits_on_a_held_key_with_the_log() {
    every_path_waits_on_a_held_key(true);
}

/// A DEL over a (core 1, its log held: the part applied but not durable) and b (the last core): both parts hold and
/// the walk's sync waits on core 1; GET a, GET b and the DEL wait as long as core 1's log is held (b's part is durable,
/// but the release must wait for every part). With `full_ring` the sync's answer then finds the ring back full: kept
/// and retried. Once core 1's batch is written, everything answers.
fn release_waits_for_a_slow_owner_log(full_ring: bool) {
    assert_eq!(get_cpu_id(), 0, "the boot CPU drains its ring only inside block_on");
    let _s = Session::start();
    let cores = cpu_count();
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-slow-a").remove(0);
    let kb = keys_of(cb, 1, "hold-slow-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"v");
    HOLD[ca].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "both parts held and the sync waiting on core 1", |cl| {
        assert!(cl[0].out.is_empty(), "the DEL answered before core 1's part was durable: {:?}", cl[0].out);
        jobs_on(ca).holding == 1 && jobs_on(cb).holding == 1 && info(ca).syncs == 1
    });
    cl.push(Client::small(cmd(&[b"GET", &kb])));
    cl.push(Client::small(cmd(&[b"GET", &ka])));
    // b's part becomes durable (its sync answered); the walk still waits for core 1's.
    let early = |cl: &[Client]| {
        assert!(cl.iter().all(|c| c.out.is_empty()), "answered before core 1's part was durable: {:?}", cl[1].out);
    };
    until(&mut cl, &mut sh, "b's part durable", |cl| {
        early(cl);
        let ib = info(cb);
        ib.syncs == 0 && ib.durable >= ib.appended
    });
    drive(&mut cl, &mut sh, 300);
    early(&cl);
    let ia = info(ca);
    assert!(ia.durable < ia.appended, "core 1's part is durable: the test is vacuous: {ia:?}");
    assert_eq!((jobs_on(ca).holding, jobs_on(cb).holding), (1, 1), "a hold ended before every part was durable");
    if full_ring {
        assert!(fill_ring_to_bsp(ca) > 0, "the ring was full already");
        let retries = info(ca).stats.answer_retries;
        HOLD[ca].store(false, Ordering::SeqCst);
        run_on(ca, kick_here, 0).expect("run_on");
        let deadline = time::now() + Duration::from_secs(10);
        while info(ca).stats.answer_retries == retries {
            assert!(time::now() < deadline, "the sync's answer was never refused: {:?}", info(ca));
        }
        assert_eq!(info(ca).syncs, 1, "the refused sync answer was dropped");
    } else {
        HOLD[ca].store(false, Ordering::SeqCst);
        run_on(ca, kick_here, 0).expect("run_on");
    }
    until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!(cl[0].out, int(2));
    assert_eq!(cl[1].out, NIL);
    assert_eq!(cl[2].out, NIL);
    wait_quiet(&mut cl, &mut sh);
    assert_eq!(info(ca).syncs, 0);
}

#[test_case]
fn holds_the_release_waits_for_a_slow_owner_log() {
    release_waits_for_a_slow_owner_log(false);
}

#[test_case]
fn holds_a_sync_answer_to_a_full_ring_is_retried() {
    release_waits_for_a_slow_owner_log(true);
}

/// A connection gone while its walk waits for core 1's part to be durable (both parts applied and held): the dead
/// connection keeps draining, its holds stay (a GET of b waits) until the sync is answered; then every release goes
/// out, both keys are deleted and every sequencer ends idle.
#[test_case]
fn holds_a_connection_gone_while_syncing_waits_then_releases() {
    let _s = Session::start();
    let (mut conn, mut sh) = setup();
    let cores = cpu_count();
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-gone-sync-a").remove(0);
    let kb = keys_of(cb, 1, "hold-gone-sync-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"v");
    let released: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    HOLD[ca].store(true, Ordering::SeqCst);
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let input = del(&[ka.clone(), kb.clone()]);
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        let mut fed = 0;
        while !(jobs_on(ca).holding == 1 && jobs_on(cb).holding == 1 && info(ca).syncs == 1) {
            assert!(time::now() < deadline, "the walk never reached its sync");
            assert!(pipe.tx.is_empty(), "the DEL answered before core 1's part was durable: {:?}", pipe.tx);
            fed += pipe.feed(&input[fed..]);
            conn.poll(&mut pipe, &mut sh);
            YieldNow(false).await;
        }
        for _ in 0..200 {
            assert!(conn.drain(&mut sh), "the dead connection ended before its sync was answered");
            sh.flush_releases();
            YieldNow(false).await;
        }
    });
    assert_eq!((jobs_on(ca).holding, jobs_on(cb).holding), (1, 1), "a dead walk released before durability");
    let mut cl = vec![Client::small(cmd(&[b"GET", &kb]))];
    until(&mut cl, &mut sh, "GET b waiting on its core", |cl| {
        assert!(cl[0].out.is_empty(), "GET b answered while its part was held: {:?}", cl[0].out);
        jobs_on(cb).registered >= 2
    });
    HOLD[ca].store(false, Ordering::SeqCst);
    run_on(ca, kick_here, 0).expect("run_on");
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        while conn.drain(&mut sh) || sh.pending_releases() > 0 {
            assert!(time::now() < deadline, "the dead connection did not drain");
            sh.flush_releases();
            YieldNow(false).await;
        }
    });
    assert!(pipe.tx.is_empty(), "a dead connection wrote");
    until(&mut cl, &mut sh, "GET b", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, NIL);
    wait_quiet(&mut cl, &mut sh);
    let now: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    assert_eq!(now - released, 2, "the dead walk's holds were not released by their release");
    assert_eq!(get(&ka), NIL);
}

/// A DEL over keys of cores 1, 2 and 3 whose part on core 2 is refused (its log full): the client gets that error,
/// core 1's part stays applied (and is released), core 2 is unchanged and core 3 is never visited.
#[test_case]
fn holds_a_refused_part_ends_the_walk() {
    let _s = Session::start();
    let cores = cpu_count();
    assert!(cores >= 4, "needs 4 cores");
    let keys: Vec<Vec<u8>> = (1..4).map(|c| keys_of(c, 1, "hold-refused").remove(0)).collect();
    set_all(&keys, b"v");
    let before: Vec<jobs::JobStats> = (0..cores).map(jobs_stats).collect();
    FULL[2].store(true, Ordering::SeqCst);
    assert_eq!(ask(&del(&keys), 1), b"-ERR WAL full: write refused\r\n");
    FULL[2].store(false, Ordering::SeqCst);
    let mut sh = Shared::new();
    wait_quiet(&mut [], &mut sh);
    let after: Vec<jobs::JobStats> = (0..cores).map(jobs_stats).collect();
    assert_eq!(after[1].released, before[1].released + 1, "core 1's hold was not released");
    assert_eq!(after[3].holds, before[3].holds, "the walk went past a refused part");
    assert_eq!(get(&keys[0]), NIL, "core 1's part was undone");
    assert_eq!(get(&keys[1]), bulk(b"v"), "the refused part changed its key");
    assert_eq!(get(&keys[2]), bulk(b"v"), "the walk went past a refused part");
}

/// A hold taken by `reserve_hold` and turned into a hold by its part's success (as `execute_held` does), on this core.
pub(super) fn take_hold(keys: &SeqKeys<'_>) -> Hold {
    let (p, waiting) = reserve_hold(keys).expect("a hold free");
    assert!(!waiting, "nothing holds these keys");
    match hold_ran(p, Op::DelMany, Outcome::Int(1)) {
        Outcome::Held { n: 1, hold, .. } => hold,
        o => panic!("a part's success did not hold: {o:?}"),
    }
}

/// A `KV_UNHOLD` naming `holds`, with its count word `n`.
fn unhold_message(n: u64, holds: &[Hold]) -> Message {
    let mut m = Message::new(crate::reactor::kinds::KV_UNHOLD, 0);
    m.payload[0] = n;
    for (w, h) in m.payload[1..].iter_mut().zip(holds) {
        *w = h.pack();
    }
    m
}

/// A release names its hold by (id, epoch): once the hold ended (by its release, or because the log failed) and its
/// job was reused, the old release frees nothing, directly or in a `KV_UNHOLD` (whose count is capped); the live one
/// does. `Hold` packs into one word at its bounds.
#[test_case]
fn holds_a_stale_release_frees_nothing_after_reuse() {
    setup();
    for h in [Hold { id: 0, epoch: 0 }, Hold { id: u16::MAX, epoch: u32::MAX }, Hold { id: 0x1234, epoch: 1 << 31 }] {
        assert_eq!(Hold::unpack(h.pack()), h);
    }
    assert!(jobs::idle() && jobs::inspect().holds == 0, "this core's jobs are in use: {:?}", jobs::inspect());
    let k = SeqKeys::One(0x5ee1_0000_0001);
    let base = jobs::inspect().stats;
    let h1 = take_hold(&k);
    assert!(jobs::conflicts(&k) && jobs::inspect().holding == 1);
    jobs::unhold(h1);
    assert!(!jobs::conflicts(&k) && jobs::idle(), "a live release freed nothing");
    let h2 = take_hold(&k);
    assert_eq!((h2.id, h2.epoch), (h1.id, h1.epoch.wrapping_add(1)), "the job was not reused: the test is vacuous");
    jobs::unhold(h1);
    assert!(jobs::conflicts(&k) && jobs::inspect().holding == 1, "a stale release freed the job's next hold");
    // Stale ones in one message (the count past the batch is capped): h1, a later epoch, a reads' job, an id past
    // every job.
    let stale = [
        h1,
        Hold { id: h2.id, epoch: h2.epoch.wrapping_add(1) },
        Hold { id: 0, epoch: 1 },
        Hold { id: u16::MAX, epoch: h2.epoch },
        h1,
    ];
    assert_eq!(stale.len(), UNHOLD_BATCH);
    let _ = jobs::handle_unhold(1, &unhold_message(UNHOLD_BATCH as u64 + 40, &stale));
    assert!(jobs::conflicts(&k) && jobs::inspect().holding == 1, "a stale release in a message freed a hold");
    // The log failed: the hold ends without its release; the release that comes later is stale for the next hold.
    jobs::fail_holds();
    assert!(!jobs::conflicts(&k) && jobs::inspect().holds == 0, "fail_holds left a hold");
    let h3 = take_hold(&k);
    assert_eq!(h3.id, h2.id, "the job was not reused: the test is vacuous");
    jobs::unhold(h2);
    assert!(jobs::conflicts(&k), "a release that came after the log failed freed the job's next hold");
    let _ = jobs::handle_unhold(1, &unhold_message(1, &[h3]));
    assert!(!jobs::conflicts(&k) && jobs::idle() && jobs::inspect().holds == 0, "{:?}", jobs::inspect());
    let s = jobs::inspect().stats;
    assert_eq!(s.released - base.released, 2, "{s:?}");
    assert_eq!(s.stale_releases - base.stale_releases, 2 + UNHOLD_BATCH as u64, "{s:?}");
    assert_eq!(s.holds_failed - base.holds_failed, 1, "{s:?}");
}

/// Holds at exactly their budget (`hold_budget`, the test limit off): the next part is refused (`Busy`) and registers
/// nothing, on a held key or a free one or as a barrier; every job of the reads' budget is still free; one release
/// frees exactly one hold.
#[test_case]
fn holds_the_budget_at_exactly_full() {
    setup();
    assert_eq!(HOLD_LIMIT[get_cpu_id()].load(Ordering::SeqCst), usize::MAX);
    assert!(jobs::idle() && jobs::inspect().holds == 0, "this core's jobs are in use: {:?}", jobs::inspect());
    let budget = jobs::hold_budget();
    let key = |i: usize| SeqKeys::One(0xb0d6_0000_0000 + i as u64);
    let busy = jobs::inspect().stats.holds_busy;
    let mut held = Vec::new();
    while let Some((p, waiting)) = reserve_hold(&key(held.len())) {
        assert!(!waiting && held.len() < budget, "more holds than the budget: {}", held.len());
        let Outcome::Held { hold, .. } = hold_ran(p, Op::FlushAll, Outcome::Ok) else { panic!("no hold") };
        held.push(hold);
    }
    assert_eq!(held.len(), budget, "holds taken");
    let i = jobs::inspect();
    assert_eq!((i.holds, i.holding, i.registered, i.jobs), (budget, budget, budget, 0), "{i:?}");
    assert!(reserve_hold(&key(0)).is_none(), "a part on a held key got a hold");
    assert!(reserve_hold(&key(budget + 1)).is_none(), "a part on a free key got a hold");
    assert!(reserve_hold(&SeqKeys::All).is_none(), "a barrier got a hold");
    let i = jobs::inspect();
    assert_eq!(i.registered, budget, "a refused part registered in the sequencer");
    assert_eq!(i.stats.holds_busy - busy, 4, "{i:?}");
    // Holds never take a read's job.
    let reads: Vec<_> = (0..jobs::MAX_JOBS)
        .map(|i| jobs::reserve(&key(budget + 10 + i), Need::Read).expect("a read's job taken by the holds"))
        .collect();
    assert!(jobs::reserve(&key(0x10_0000), Need::Read).is_none(), "more read jobs than MAX_JOBS");
    for p in reads {
        jobs::cancel(p);
    }
    // One release: one hold free, no more.
    jobs::unhold(held.pop().expect("a hold"));
    let (p, _) = reserve_hold(&key(budget + 2)).expect("no hold free after a release");
    let Outcome::Held { hold, .. } = hold_ran(p, Op::FlushAll, Outcome::Ok) else { panic!("no hold") };
    held.push(hold);
    assert!(reserve_hold(&key(budget + 3)).is_none(), "two holds free after one release");
    for h in held {
        jobs::unhold(h);
    }
    let i = jobs::inspect();
    assert!(jobs::idle() && i.holds == 0 && i.jobs == 0 && i.registered == 0, "{i:?}");
}

/// Core 1 with one hold allowed, taken by a walk stopped after core 1: a second walk (from core 2) is refused there
/// (`Busy`) again and again and goes no further (its keys of core 1 and of its own core stay); once the first walk
/// ends, the second gets the hold and ends too.
#[test_case]
fn holds_one_hold_left_serves_one_walk_at_a_time() {
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let c = 1;
    let a = [keys_of(c, 1, "hold-one-a").remove(0), keys_of(cores - 1, 1, "hold-one-a3").remove(0)];
    let b = [keys_of(c, 1, "hold-one-b").remove(0), keys_of(2, 1, "hold-one-b2").remove(0)];
    set_all(&[a[0].clone(), a[1].clone(), b[0].clone(), b[1].clone()], b"v");
    HOLD_LIMIT[c].store(1, Ordering::SeqCst);
    WALK_GATE[me].store(cores - 1, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&a))];
    until(&mut cl, &mut sh, "the first walk's hold on core 1", |_| jobs_on(c).holding == 1);
    let busy = jobs_stats(c).holds_busy;
    let r = Remote::start(2, vec![del(&b)]);
    until(&mut cl, &mut sh, "the second walk refused", |_| jobs_stats(c).holds_busy > busy + 2);
    assert!(!r.done(), "the second walk ended without its hold: {:?}", r.replies());
    assert_eq!(get(&b[0]), bulk(b"v"), "a refused part changed its key");
    assert_eq!(get(&b[1]), bulk(b"v"), "the walk went past a refused part");
    assert_eq!(jobs_on(c).holds, 1);
    open_gates();
    until(&mut cl, &mut sh, "both walks", |cl| r.done() && one_reply(&cl[0].out));
    HOLD_LIMIT[c].store(usize::MAX, Ordering::SeqCst);
    assert_eq!(cl[0].out, int(2));
    assert_eq!(r.replies()[0], int(2));
    for k in a.iter().chain(&b) {
        assert_eq!(get(k), NIL);
    }
    wait_quiet(&mut cl, &mut sh);
}

/// Two walks over the same keys of cores 1 and 2, from the boot CPU and from the last core: the first is stopped
/// after core 1, the second meets it there and waits without going on to core 2 (holds are taken in ascending order,
/// never around a wait); once the first goes on, both end (no deadlock), the first deleting both keys.
#[test_case]
fn holds_two_walks_meeting_on_a_core_do_not_deadlock() {
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let ka = keys_of(1, 1, "hold-meet-a").remove(0);
    let kb = keys_of(2, 1, "hold-meet-b").remove(0);
    let mut sh = Shared::new();
    for round in 0..4 {
        set_all(&[ka.clone(), kb.clone()], b"v");
        WALK_GATE[me].store(2, Ordering::SeqCst);
        let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
        until(&mut cl, &mut sh, "the first walk on core 1", |_| jobs_on(1).holding == 1);
        // The second lists the keys the other way round.
        let r = Remote::start(cores - 1, vec![del(&[kb.clone(), ka.clone()])]);
        until(&mut cl, &mut sh, "the second walk waiting on core 1", |_| jobs_on(1).registered == 2);
        drive(&mut cl, &mut sh, 100);
        assert_eq!(jobs_on(2).holds, 0, "round {round}: the second walk took core 2 while it waited on core 1");
        assert_eq!(get(&kb), bulk(b"v"), "round {round}");
        assert!(!r.done() && cl[0].out.is_empty(), "round {round}");
        open_gates();
        until(&mut cl, &mut sh, "both walks", |cl| r.done() && one_reply(&cl[0].out));
        assert_eq!(cl[0].out, int(2), "round {round}");
        assert_eq!(r.replies()[0], int(0), "round {round}");
        wait_quiet(&mut cl, &mut sh);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Fix round: a sync with every credit waiting on its hold, releases refused by a full ring, a sync to a stalled owner,
// a part's answer kept for ring room while its owner's log fails.

/// A walk stopped after a's part (core 1, its log held, so the sync must wait there), then GETs of a from several
/// connections of this core until every credit to core 1 waits on a's hold: the walk's sync still goes out (its own
/// credits), the walk ends, and every GET answers. With syncs on the ordinary credits this hangs.
#[test_case]
fn holds_a_sync_goes_out_while_every_credit_waits_on_its_hold() {
    let _s = Session::start();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-credit-a").remove(0);
    let kb = keys_of(cb, 1, "hold-credit-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"v");
    HOLD[ca].store(true, Ordering::SeqCst);
    WALK_GATE[me].store(cb, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "a's part held", |_| jobs_on(ca).holding == 1);
    let (per, all) = (sh.conn_credit_max() as usize, sh.credit_max() as usize);
    let n = per + 2;
    for _ in 0..all.div_ceil(per) + 1 {
        cl.push(Client::small(cmd(&[b"GET", &ka]).repeat(n)));
    }
    until(&mut cl, &mut sh, "every credit to core 1 waiting on a's hold", |_| jobs_on(ca).registered > all);
    open_gates();
    HOLD[ca].store(false, Ordering::SeqCst);
    run_on(ca, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "the DEL and every GET", |cl| {
        one_reply(&cl[0].out) && cl[1..].iter().all(|c| c.out.len() >= NIL.len() * n)
    });
    assert_eq!(cl[0].out, int(2));
    for (i, c) in cl[1..].iter().enumerate() {
        assert_eq!(c.out, NIL.repeat(n), "reader {i}");
    }
    wait_quiet(&mut cl, &mut sh);
}

/// Drives a connection of this core with `input` until `ready`, then kills it and drains it `passes` times
/// (asserting it is not done); whether `ready` came.
pub(super) fn feed_then_kill(conn: &mut Conn, sh: &mut Shared, input: &[u8], ready: impl Fn() -> bool, passes: usize) {
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        let mut fed = 0;
        while !ready() {
            assert!(time::now() < deadline, "the walk never got there");
            fed += pipe.feed(&input[fed..]);
            conn.poll(&mut pipe, sh);
            YieldNow(false).await;
        }
        for _ in 0..passes {
            assert!(conn.drain(sh), "the dead connection ended early");
            sh.flush_releases();
            YieldNow(false).await;
        }
    });
    assert!(pipe.tx.is_empty(), "a dead connection wrote");
}

/// Drains a dead connection to its end.
pub(super) fn drain_dead(conn: &mut Conn, sh: &mut Shared) {
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        while conn.drain(sh) || sh.pending_releases() > 0 {
            assert!(time::now() < deadline, "the dead connection did not drain");
            sh.flush_releases();
            YieldNow(false).await;
        }
    });
}

/// A connection gone with its walk's syncs not sent yet (no sync credit): the dead walk keeps its holds and its
/// syncs, and once a sync credit is back it sends them, then every release; both keys are deleted.
#[test_case]
fn holds_a_connection_gone_with_its_sync_unsent_still_syncs_then_releases() {
    let _s = Session::start();
    let (mut conn, mut sh) = setup();
    let cores = cpu_count();
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-unsent-a").remove(0);
    let kb = keys_of(cb, 1, "hold-unsent-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"v");
    let released: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    sh.set_sync_max(0);
    let both_held = || jobs_on(ca).holding == 1 && jobs_on(cb).holding == 1;
    feed_then_kill(&mut conn, &mut sh, &del(&[ka.clone(), kb.clone()]), both_held, 200);
    assert!(both_held(), "a dead walk released before its syncs");
    assert_eq!((info(ca).syncs, info(cb).syncs), (0, 0), "a sync went out without a credit");
    sh.set_sync_max(4);
    drain_dead(&mut conn, &mut sh);
    wait_quiet(&mut [], &mut sh);
    let now: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    assert_eq!(now - released, 2);
    assert_eq!(get(&ka), NIL);
    assert_eq!(get(&kb), NIL);
}

/// Releases that find the ring full (`UNHOLD_FAIL`) are sent again on later passes: the DEL answers only once they
/// are out; for a dead connection too, which keeps draining until they are.
#[test_case]
fn holds_a_release_refused_by_a_full_ring_is_sent_again() {
    use crate::kv::server::UNHOLD_FAIL;
    setup();
    let cores = cpu_count();
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-unfull-a").remove(0);
    let kb = keys_of(cb, 1, "hold-unfull-b").remove(0);
    let mut sh = Shared::new();
    // A live connection.
    set_all(&[ka.clone(), kb.clone()], b"v");
    UNHOLD_FAIL.store(40, Ordering::SeqCst);
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "the DEL", |cl| one_reply(&cl[0].out));
    assert_eq!(UNHOLD_FAIL.load(Ordering::SeqCst), 0, "answered before its releases went out");
    assert_eq!(cl[0].out, int(2));
    wait_quiet(&mut cl, &mut sh);
    // A dead one.
    set_all(&[ka.clone(), kb.clone()], b"v");
    UNHOLD_FAIL.store(usize::MAX / 2, Ordering::SeqCst);
    let released: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    let mut conn = Conn::new(cores);
    let both_held = || jobs_on(ca).holding == 1 && jobs_on(cb).holding == 1;
    feed_then_kill(&mut conn, &mut sh, &del(&[ka.clone(), kb.clone()]), both_held, 100);
    assert!(both_held(), "a release went out through a full ring");
    UNHOLD_FAIL.store(0, Ordering::SeqCst);
    drain_dead(&mut conn, &mut sh);
    wait_quiet(&mut [], &mut sh);
    let now: u64 = (0..cores).map(|c| jobs_stats(c).released).sum();
    assert_eq!(now - released, 2);
    assert_eq!(get(&ka), NIL);
}

/// A walk's sync reaches core 1 while its remote queue is stalled (a write without room in the held batch) with a
/// GET of the walk's own held key queued behind it: the sync does not queue behind them, it is answered once the
/// batch is written, and then everything answers.
#[test_case]
fn holds_a_sync_to_a_stalled_owner_is_answered() {
    let _s = Session::start();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-stsync-a").remove(0);
    let kb = keys_of(cb, 1, "hold-stsync-b").remove(0);
    let kx = keys_of(ca, 2, "hold-stsync-x");
    set_all(&[ka.clone(), kb.clone()], b"v");
    HOLD[ca].store(true, Ordering::SeqCst);
    WALK_GATE[me].store(cb, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "a's part held", |_| jobs_on(ca).holding == 1);
    cl.push(Client::new(big_set(&kx[0], 1)));
    until(&mut cl, &mut sh, "the first big write pending", |_| info(ca).held >= 1);
    cl.push(Client::new(big_set(&kx[1], 2)));
    until(&mut cl, &mut sh, "the second stalled", |_| info(ca).stalled == 1);
    cl.push(Client::small(cmd(&[b"GET", &ka])));
    until(&mut cl, &mut sh, "the GET of a queued behind it", |_| info(ca).stalled == 2);
    open_gates();
    until(&mut cl, &mut sh, "the sync waiting on core 1", |_| info(ca).syncs == 1);
    drive(&mut cl, &mut sh, 100);
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered with core 1's batch held");
    HOLD[ca].store(false, Ordering::SeqCst);
    run_on(ca, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!(cl[0].out, int(2));
    assert_eq!((cl[1].out.as_slice(), cl[2].out.as_slice()), (OK, OK));
    assert_eq!(cl[3].out, NIL, "the GET ran before the DEL's release");
    wait_quiet(&mut cl, &mut sh);
}

/// A DEL whose part on core 1 needed a table read: when it completes, its answer (it holds) finds the ring to this
/// core full and is kept for later; meanwhile core 1's log fails. The answer still goes out, the walk's sync gets the
/// error, the client gets it, the hold taken ends with the walk's release, and every sequencer ends idle; after a
/// restart a is back.
#[test_case]
fn holds_a_part_answer_kept_for_ring_room_while_its_owner_log_fails() {
    assert_eq!(get_cpu_id(), 0, "the boot CPU drains its ring only inside block_on");
    let _s = Session::start();
    freeze_at_all(SMALL);
    let cores = cpu_count();
    let (ca, cb) = (1, cores - 1);
    let ka = keys_of(ca, 1, "hold-ringfail-a").remove(0);
    let kb = keys_of(cb, 1, "hold-ringfail-b").remove(0);
    set_all(&[ka.clone(), kb.clone()], b"v");
    flush_all();
    lsm::READ_HOLD[ca].store(true, Ordering::SeqCst);
    HOLD[ca].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[ka.clone(), kb.clone()]))];
    until(&mut cl, &mut sh, "a's part reading", |_| jobs_on(ca).holds == 1);
    // From here until the log failed, nothing runs `block_on` here: the ring stays full.
    assert!(fill_ring_to_bsp(ca) > 0, "the ring was full already");
    let retries = jobs_stats(ca).answer_retries;
    lsm::READ_HOLD[ca].store(false, Ordering::SeqCst);
    wake_readers(ca);
    let deadline = time::now() + Duration::from_secs(10);
    while jobs_stats(ca).answer_retries == retries {
        assert!(time::now() < deadline, "the part's answer never met the full ring: {:?}", jobs_on(ca));
    }
    FAIL_NEXT[ca].store(true, Ordering::SeqCst);
    HOLD[ca].store(false, Ordering::SeqCst);
    run_on(ca, kick_here, 0).expect("run_on");
    while !info(ca).failed {
        assert!(time::now() < deadline + Duration::from_secs(10), "core 1's log never failed");
    }
    until(&mut cl, &mut sh, "the DEL", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, IO);
    wait_quiet(&mut cl, &mut sh);
    drop(cl);
    recover(ca);
    assert_eq!(get(&ka), bulk(b"v"));
}

// ---------------------------------------------------------------------------------------------------------------------
// Parked parts (roadmap 8.1b): the log failing under one, and one near the largest record under steady small writes.

/// On this core: SETs of 512-byte values straight into the store and the log (no reply waits) until one finds no
/// room; how many ran.
pub(super) fn fill_store_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let h = hasher();
    for (i, k) in keys_of(me, 2000, "hold-fill").iter().enumerate() {
        match execute(Op::Set, Args::Key { hash: h.hash(k), key: k, value: &value(k, 0), n: 0 }) {
            Ran::Done(Outcome::Ok) => {}
            Ran::Busy => return i as u64,
            r => panic!("filling core {me}'s store: {r:?}"),
        }
    }
    panic!("core {me}'s store never filled");
}

/// On this core: one record of over half a batch in the log's active batch.
pub(super) fn half_fill_batch_here(_: usize) -> u64 {
    let k = keys_of(get_cpu_id(), 1, "hold-half").remove(0);
    let v = vec![7u8; half_batch()];
    let ran = execute(Op::Set, Args::Key { hash: hasher().hash(&k), key: &k, value: &v, n: 0 });
    u64::from(matches!(ran, Ran::Done(Outcome::Ok)))
}

/// The log of core `c` fails its next batch, which is written now.
pub(super) fn fail_log(c: usize) {
    FAIL_NEXT[c].store(true, Ordering::SeqCst);
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
}

/// Core 1's log fails while an MSET's part is parked there with its hold: for want of room in the stores (every frozen
/// slot waits for its flush, held), or in the log's batch (`batch`). The part ends with the error, so the client gets
/// it and every sequencer ends idle.
fn a_parked_part_ends_when_its_owner_log_fails(batch: bool) {
    let _s = Session::start();
    let c = 1;
    let (ka, kb) = (keys_of(c, 2, "hold-pfail-a"), keys_of(2, 2, "hold-pfail-b"));
    set_all(&kb, b"v");
    HOLD[c].store(true, Ordering::SeqCst);
    // No two of the batch's records fit one batch: of the two parts parked then, the first gets the next batch when
    // this one is sealed, so the second is still parked when the write fails.
    let parts = if batch {
        assert_eq!(run_on(c, half_fill_batch_here, 0), Ok(1));
        2
    } else {
        freeze_at_all(SMALL);
        lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
        assert!(run_on(c, fill_store_here, 0).expect("run_on") > 0);
        1
    };
    let v = vec![9u8; if batch { half_batch() } else { 512 }];
    let parked = jobs_stats(c).holds_parked;
    let mut sh = Shared::new();
    let mut cl = Vec::new();
    for (a, b) in ka.iter().zip(&kb).take(parts) {
        cl.push(Client::new(cmd(&[b"MSET", b, b"new", a, &v])));
        until(&mut cl, &mut sh, "the part parked", |cl| jobs_stats(c).holds_parked >= parked + cl.len() as u64);
    }
    drive(&mut cl, &mut sh, 50);
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered with its part parked");
    fail_log(c);
    until(&mut cl, &mut sh, "the errors", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert!(cl.iter().all(|c| c.out == IO), "{:?}", cl.last().map(|c| &c.out));
    assert_eq!(get(&kb[parts - 1]), bulk(b"v"), "the walk went past a failed part");
    wait_quiet(&mut cl, &mut sh);
}

#[test_case]
fn holds_a_part_parked_for_store_room_ends_when_its_owner_log_fails() {
    a_parked_part_ends_when_its_owner_log_fails(false);
}

#[test_case]
fn holds_a_part_parked_for_batch_room_ends_when_its_owner_log_fails() {
    a_parked_part_ends_when_its_owner_log_fails(true);
}

/// A key of `len` bytes that core `c` owns.
pub(super) fn big_key_of(c: usize, len: usize) -> Vec<u8> {
    let h = hasher();
    let mut k = vec![b'K'; len];
    for i in 0..u32::MAX {
        k[..4].copy_from_slice(&i.to_le_bytes());
        if shard::owner(h.hash(&k), cpu_count()) == c {
            return k;
        }
    }
    unreachable!("no key for core {c}")
}

static STREAM_STOP: AtomicBool = AtomicBool::new(false);
static STREAM_DONE: AtomicBool = AtomicBool::new(false);
static STREAM_WRITES: AtomicU64 = AtomicU64::new(0);

/// A task that keeps a few 8 KiB writes in its core's active batch (looked at every pass, no reply waits), so a batch
/// in flight always finds some of the next one filled when it completes, until `STREAM_STOP`.
async fn small_writes(_: usize) {
    let k = keys_of(get_cpu_id(), 1, "hold-stream").remove(0);
    let v = vec![b's'; 8 << 10];
    while !STREAM_STOP.load(Ordering::Acquire) {
        if crate::kv::wal::inspect(|i| i.pending_records).is_none_or(|n| n >= 4) {
            YieldNow(false).await;
            continue;
        }
        match execute(Op::Set, Args::Key { hash: hasher().hash(&k), key: &k, value: &v, n: 0 }) {
            Ran::Done(_) => {
                STREAM_WRITES.fetch_add(1, Ordering::Relaxed);
            }
            Ran::Busy => {}
            Ran::Defer(p) => jobs::cancel(p),
        }
        YieldNow(false).await;
    }
    STREAM_DONE.store(true, Ordering::Release);
}

/// Starts the small writes ([`small_writes`]) on core `c` and waits until they run.
pub(super) fn start_stream(c: usize) {
    STREAM_STOP.store(false, Ordering::SeqCst);
    STREAM_DONE.store(false, Ordering::SeqCst);
    STREAM_WRITES.store(0, Ordering::SeqCst);
    reactor::spawn_on(c, small_writes, 0).expect("spawn_on");
    until(&mut [], &mut Shared::new(), "the small writes", |_| STREAM_WRITES.load(Ordering::SeqCst) > 100);
}

pub(super) fn stop_stream(cl: &mut [Client], sh: &mut Shared) {
    STREAM_STOP.store(true, Ordering::SeqCst);
    until(cl, sh, "the stream's end", |_| STREAM_DONE.load(Ordering::SeqCst));
}

/// A write whose part's record needs nearly a whole batch, while its owner takes small local writes every pass: it
/// still gets its batch (right after one is sealed), for a walk's parked part and for a stalled remote request.
#[test_case]
fn holds_a_part_near_the_largest_record_is_not_starved_by_small_writes() {
    let _s = Session::start();
    let c = 1;
    let big = big_key_of(c, MAX_VALUE - 64);
    let other = keys_of(2, 1, "hold-starve").remove(0);
    for walk in [true, false] {
        let mut sh = Shared::new();
        start_stream(c);
        let parked = jobs_stats(c).holds_parked;
        let input = if walk { del(&[big.clone(), other.clone()]) } else { cmd(&[b"DEL", &big]) };
        let mut cl = vec![Client::new(input)];
        until(&mut cl, &mut sh, "the large write", |cl| one_reply(&cl[0].out));
        assert_eq!(cl[0].out, int(0));
        stop_stream(&mut cl, &mut sh);
        if walk {
            assert!(jobs_stats(c).holds_parked > parked, "the part never parked: the test is vacuous");
        }
        wait_quiet(&mut cl, &mut sh);
    }
}
