//! In-QEMU tests of MSET and MSETNX (roadmap 8.1b, ADR 0012), with the log on and off: every route (this core, one
//! other core, a walk over several) and the redo records after a restart; MSETNX over keys that live in tables; readers
//! never see new a then old b; and MSETNX's second pass, its writes under the holds of its check: every credit with
//! requests that wait for the hold, a stalled owner, writes parked for room (more than their credits), a refused one, a
//! failed log, a connection gone in each phase, a stale hold, a check that finds its key on the last core; and the
//! largest request.

use alloc::{boxed::Box, format, vec, vec::Vec};
use core::sync::atomic::Ordering;

use super::{
    bulk, cmd,
    holds::{
        IO, NIL, OK, Remote, ask, del, drain_dead, fail_log, feed_then_kill, fill_store_here, half_fill_batch_here,
        int, jobs_on, one_reply, open_gates, set_all, start_stream, stop_stream, take_hold, until, wait_quiet,
    },
    keys_of,
    lsm::{SMALL, flush_all, freeze_at_all, freeze_now_here, kick_flusher_here, lsm_info, value, wake_readers},
    setup,
    wal::{Client, Session, big_set, drive, get, half_batch, info, jobs_stats, kick_here, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    dma::{self, BLOCK_CAP_CHUNKS, DmaBuf, SizeClass},
    kv::{
        Args, Fail, KeyRef, Lent, Op, Outcome, Ran, apply_held, execute, executed, hasher,
        jobs::{self, APPLY_FLAG, Hold, SeqKeys, Target},
        lsm, pairs_message,
        server::{APPLY_GATE, MAX_FRAME, MAX_VALUE, Shared, WALK_GATE},
        set_memory_cap,
        wal::{self, FULL, HOLD},
    },
    reactor::{self, block_on},
    run_on,
    time::{self, Duration},
};

const WAL_FULL: &[u8] = b"-ERR WAL full: write refused\r\n";
const TABLE_IO: &[u8] = b"-ERR table read failed\r\n";
const OOM: &[u8] = b"-OOM command not allowed when used memory > 'maxmemory'.\r\n";
const DISK_FULL: &[u8] = b"-ERR disk full: no room to flush, write refused\r\n";

/// `name k v k v ...`.
fn pairs(name: &[u8], kv: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut args = vec![name];
    args.extend(kv.iter().flat_map(|&(k, v)| [k, v]));
    cmd(&args)
}

/// MSETNX of every key to `v`.
pub(super) fn msetnx(keys: &[Vec<u8>], v: &[u8]) -> Vec<u8> {
    pairs(b"MSETNX", &keys.iter().map(|k| (&k[..], v)).collect::<Vec<_>>())
}

fn mset(keys: &[Vec<u8>], v: &[u8]) -> Vec<u8> {
    pairs(b"MSET", &keys.iter().map(|k| (&k[..], v)).collect::<Vec<_>>())
}

/// Whether `n` large writes wait on core `c`, whose committer is held: the first applied, not durable, the others
/// stalled. One look at the core: two would each see another moment.
fn big_writes(c: usize, n: usize) -> bool {
    let i = info(c);
    (i.held, i.stalled) == (n, n - 1)
}

/// One key of each of `cores`.
fn one_of(cores: &[usize], tag: &str) -> Vec<Vec<u8>> {
    cores.iter().map(|&c| keys_of(c, 1, tag).remove(0)).collect()
}

/// `input` on a client of this core, answered.
fn run(input: Vec<u8>) -> Vec<u8> {
    let (mut sh, mut cl) = (Shared::new(), vec![Client::new(input)]);
    until(&mut cl, &mut sh, "a reply", |cl| one_reply(&cl[0].out));
    cl.remove(0).out
}

fn total(f: impl Fn(&jobs::JobStats) -> u64) -> u64 {
    (0..cpu_count()).map(|c| f(&jobs_stats(c))).sum()
}

// ---------------------------------------------------------------------------------------------------------------------
// Replies and routes

/// Both commands on every route: keys of this core, of one other core (each one step there, no hold taken), of all;
/// a key named twice, empty keys and values, long keys, a value larger than the arena, as many pairs as fit a request;
/// MSETNX sets all or nothing. With the log on, everything is there after a restart.
fn every_route(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let mut want: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let all: Vec<usize> = (0..cores).collect();
    for (name, on) in [("local", vec![me]), ("remote", vec![(me + 1) % cores]), ("walk", all.clone())] {
        let mut keys: Vec<Vec<u8>> = on.iter().flat_map(|&c| keys_of(c, 3, &format!("mset-{name}"))).collect();
        // A key too long to travel inline.
        let long = format!("mset-{name}-{}", "k".repeat(60));
        keys.extend(on.iter().map(|&c| keys_of(c, 1, &long).remove(0)));
        let holds = total(|s| s.holds);
        let ran: Vec<u64> = all.iter().map(|&c| executed(c)).collect();
        let vals: Vec<Vec<u8>> = (0..keys.len()).map(|i| vec![i as u8; [0, 1, 40, 700][i % 4]]).collect();
        let mut kv: Vec<(&[u8], &[u8])> = vec![(&keys[0], b"first")];
        kv.extend(keys.iter().zip(&vals).map(|(k, v)| (&k[..], &v[..])));
        assert_eq!(run(pairs(b"MSET", &kv)), OK, "{name}");
        for (k, v) in keys.iter().zip(&vals) {
            assert_eq!(get(k), bulk(v), "{name}");
        }
        // One key exists, the last: nothing is set.
        let mut fresh: Vec<Vec<u8>> = on.iter().flat_map(|&c| keys_of(c, 2, &format!("msetnx-{name}"))).collect();
        fresh.push(keys[keys.len() - 1].clone());
        assert_eq!(run(msetnx(&fresh, b"no")), int(0), "{name}");
        fresh.pop();
        for k in &fresh {
            assert_eq!(get(k), NIL, "{name}: a refused MSETNX set a key");
        }
        let mut kv: Vec<(&[u8], &[u8])> = fresh.iter().map(|k| (&k[..], &b"nx"[..])).collect();
        kv.push((&fresh[0], b"last"));
        assert_eq!(run(pairs(b"MSETNX", &kv)), int(1), "{name}");
        assert_eq!(run(msetnx(&fresh, b"again")), int(0), "{name}");
        assert_eq!(get(&fresh[0]), bulk(b"last"), "{name}");
        assert_eq!(get(&fresh[1]), bulk(b"nx"), "{name}");
        let held = total(|s| s.holds) - holds;
        assert_eq!(held > 0, on.len() > 1, "{name}: {held} holds");
        for &c in &all {
            assert!(on.contains(&c) == (executed(c) > ran[c]), "{name}: core {c} ran commands");
        }
        want.extend(keys.into_iter().zip(vals));
        want.push((fresh[0].clone(), b"last".to_vec()));
    }
    // 511 pairs over every core, values past the arena in all; and one large value.
    let many: Vec<Vec<u8>> = (0..511).map(|i| format!("mset-many:{i}").into_bytes()).collect();
    assert_eq!(run(mset(&many, &[b'm'; 300])), OK);
    want.extend(many.iter().map(|k| (k.clone(), vec![b'm'; 300])));
    let big = one_of(&all, "mset-big");
    let v: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
    assert_eq!(run(mset(&big, &v)), OK);
    want.extend(big.iter().map(|k| (k.clone(), v.clone())));
    let empty = run(pairs(b"MSET", &[(b"", b"e"), (&big[0], b""), (&big[cores - 1], b"z")]));
    assert_eq!(empty, OK);
    want.retain(|(k, _)| *k != big[0] && *k != big[cores - 1]);
    want.push((Vec::new(), b"e".to_vec()));
    want.push((big[0].clone(), Vec::new()));
    want.push((big[cores - 1].clone(), b"z".to_vec()));
    if log {
        (0..cores).for_each(|c| assert!(recover(c) > 0));
    }
    for (k, v) in &want {
        assert!(get(k) == bulk(v), "{}: not its last value", alloc::string::String::from_utf8_lossy(k));
    }
    wait_quiet(&mut [], &mut Shared::new());
    let _ = ask(&cmd(&[b"FLUSHALL"]), 1);
}

#[test_case]
fn mset_every_route() {
    every_route(false);
}

#[test_case]
fn mset_every_route_and_a_restart() {
    every_route(true);
}

/// A key without a value and too few arguments answer Redis's arity error and set nothing; a pipeline goes on, in
/// order, around them.
#[test_case]
fn mset_errors_and_a_pipeline() {
    setup();
    let k = one_of(&(0..cpu_count()).collect::<Vec<_>>(), "mset-err");
    let input = [
        cmd(&[b"MSET", &k[0], b"1", &k[1]]),
        cmd(&[b"MSETNX", &k[0], b"1", &k[1]]),
        cmd(&[b"mset", &k[0]]),
        cmd(&[b"MSETNX"]),
        cmd(&[b"EXISTS", &k[0], &k[1]]),
        mset(&k, b"5"),
        cmd(&[b"INCR", &k[0]]),
        cmd(&[b"INCR", &k[1]]),
        msetnx(&k, b"no"),
        cmd(&[b"mSeT", &k[1], b"9"]),
        cmd(&[b"INCR", &k[1]]),
        del(&k),
        msetnx(&k, b"7"),
        cmd(&[b"INCR", &k[1]]),
        del(&k),
    ]
    .concat();
    let arity = |c: &str| format!("-ERR wrong number of arguments for '{c}' command\r\n");
    let (m, nx, n) = (arity("mset"), arity("msetnx"), k.len());
    let want = format!("{m}{nx}{m}{nx}:0\r\n+OK\r\n:6\r\n:6\r\n:0\r\n+OK\r\n:10\r\n:{n}\r\n:1\r\n:8\r\n:{n}\r\n");
    assert_eq!(ask(&input, 15), want.as_bytes());
}

/// MSETNX over keys that only the tables know (every route): a key there makes it `:0`, one deleted there does not
/// count; an MSET of such keys is a blind write; all of it again after a restart.
#[test_case]
fn mset_over_keys_in_tables() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let (me, cores) = (get_cpu_id(), cpu_count());
    let routes = [vec![me], vec![1], (0..cores).collect::<Vec<_>>()];
    let tag = |r: usize| format!("mset-tab-{r}");
    for (r, on) in routes.iter().enumerate() {
        set_all(&on.iter().flat_map(|&c| keys_of(c, 2, &tag(r))).collect::<Vec<_>>(), b"t");
    }
    flush_all();
    for (r, on) in routes.iter().enumerate() {
        let k: Vec<Vec<u8>> = on.iter().flat_map(|&c| keys_of(c, 2, &tag(r))).collect();
        let last = k.len() - 1;
        assert_eq!(run(del(&k[..last])), int(last), "route {r}");
        assert_eq!(run(msetnx(&k, b"no")), int(0), "route {r}: a key in a table was not seen");
        assert_eq!(get(&k[0]), NIL, "route {r}");
        assert_eq!(run(del(&k[last..])), int(1), "route {r}");
        assert_eq!(run(msetnx(&k, b"new")), int(1), "route {r}: a deleted key counts");
    }
    flush_all();
    let k: Vec<Vec<u8>> = routes[2].iter().flat_map(|&c| keys_of(c, 2, &tag(2))).collect();
    assert_eq!(run(mset(&k[1..], b"over")), OK);
    for c in 0..cores {
        recover(c);
    }
    assert_eq!(get(&k[0]), bulk(b"new"));
    for k in &k[1..] {
        assert_eq!(get(k), bulk(b"over"));
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// Parts whose record is near the largest (values of almost `MAX_VALUE`): on one other core, and in a walk.
#[test_case]
fn mset_parts_near_the_largest_record() {
    let _s = Session::start();
    let k = one_of(&[1, 2], "mset-huge");
    let v = vec![0xA5u8; MAX_VALUE - 256];
    for (what, kv) in [("one core", vec![(&k[0][..], &v[..])]), ("a walk", vec![(&k[1], b"s"), (&k[0], &v[..])])] {
        assert_eq!(run(pairs(b"MSET", &kv)), OK, "{what}");
        assert_eq!(run(cmd(&[b"STRLEN", &k[0]])), int(v.len()), "{what}");
        assert!(recover(1) >= 1);
        assert_eq!(run(cmd(&[b"STRLEN", &k[0]])), int(v.len()), "{what}, after a restart");
        assert_eq!(run(cmd(&[b"DEL", &k[0]])), int(1), "{what}");
    }
    assert_eq!(get(&k[1]), bulk(b"s"));
    wait_quiet(&mut [], &mut Shared::new());
}

// ---------------------------------------------------------------------------------------------------------------------
// Isolation

/// A reader on core 2 reads a (core 1) then b (the last core) while the boot CPU sets both, with MSET or (from
/// nothing) MSETNX: one that saw a new never sees b old after it.
fn readers_never_see_a_new_then_b_old(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let keys = one_of(&[1, cpu_count() - 1], "mset-ab");
    let mut sh = Shared::new();
    for round in 0..12u8 {
        let nx = round % 2 == 1;
        let old = if nx {
            ask(&del(&keys), 1);
            NIL.to_vec()
        } else {
            set_all(&keys, b"old");
            bulk(b"old")
        };
        let new = [b'n', b'0' + round];
        let reads = (0..40).flat_map(|_| [cmd(&[b"GET", &keys[0]]), cmd(&[b"GET", &keys[1]])]).collect();
        let r = Remote::start(2, reads);
        drive(&mut [], &mut sh, 5 + 5 * round as usize);
        let mut cl = vec![Client::small(if nx { msetnx(&keys, &new) } else { mset(&keys, &new) })];
        until(&mut cl, &mut sh, "the write and the reader", |cl| r.done() && one_reply(&cl[0].out));
        assert_eq!(cl[0].out, if nx { int(1) } else { OK.to_vec() }, "round {round}");
        let new = bulk(&new);
        for (i, p) in r.replies().chunks(2).enumerate() {
            assert!(p.iter().all(|v| *v == old || *v == new), "round {round} pair {i}: {p:?}");
            assert!(p[0] != new || p[1] == new, "round {round} pair {i}: a new, then b old");
        }
    }
    wait_quiet(&mut [], &mut sh);
}

#[test_case]
fn mset_readers_never_see_a_new_then_b_old() {
    readers_never_see_a_new_then_b_old(false);
}

#[test_case]
fn mset_readers_never_see_a_new_then_b_old_with_the_log() {
    readers_never_see_a_new_then_b_old(true);
}

/// Between MSETNX's passes: its check holds every key and changed nothing (no record). A GET of either key waits;
/// after a's write, still; once the walk ends both answer the new value.
fn holds_between_the_passes(log: bool) {
    let _s = log.then(Session::start);
    setup();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let (ca, cb) = (1, cores - 1);
    let k = one_of(&[ca, cb], "msetnx-mid");
    let records = |c: usize| if log { info(c).appended } else { 0 };
    let before = (records(ca), records(cb));
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(msetnx(&k, b"new"))];
    until(&mut cl, &mut sh, "both checks held", |_| jobs_on(ca).holding == 1 && jobs_on(cb).holding == 1);
    cl.push(Client::small(cmd(&[b"GET", &k[0]])));
    cl.push(Client::small(cmd(&[b"GET", &k[1]])));
    let waiting = |_: &[Client]| jobs_on(ca).registered == 2 && jobs_on(cb).registered == 2;
    until(&mut cl, &mut sh, "both GETs waiting", waiting);
    assert_eq!((records(ca), records(cb)), before, "a check logged something");
    // a's write only.
    let (ea, eb) = (jobs_on(ca), jobs_on(cb));
    APPLY_GATE[me].store(cb, Ordering::SeqCst);
    let applied = |c: usize| {
        fn here(arg: usize) -> u64 {
            // SAFETY: `arg` is the caller's `&[u8]`, alive until `run_on` returned.
            let key = unsafe { *(arg as *const &[u8]) };
            let found = crate::kv::with_store(|m| m.active().get(hasher().hash(key), key).is_some());
            u64::from(found == Some(true))
        }
        let key: &[u8] = &k[usize::from(c == cb)];
        run_on(c, here, &key as *const &[u8] as usize) == Ok(1)
    };
    until(&mut cl, &mut sh, "a written", |_| applied(ca) && jobs_on(ca).holding == 1);
    drive(&mut cl, &mut sh, 100);
    assert!(!applied(cb), "the writes do not go in order");
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered between the passes");
    assert_eq!((jobs_on(ca).holds, jobs_on(cb).holds), (ea.holds, eb.holds), "a write took a hold of its own");
    open_gates();
    until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!(cl[0].out, int(1));
    assert!(cl[1].out == bulk(b"new") && cl[2].out == bulk(b"new"));
    wait_quiet(&mut cl, &mut sh);
    ask(&del(&k), 1);
}

#[test_case]
fn mset_nx_holds_its_keys_between_its_passes() {
    holds_between_the_passes(false);
}

#[test_case]
fn mset_nx_holds_its_keys_between_its_passes_with_the_log() {
    holds_between_the_passes(true);
}

/// Two MSETNX over the same keys from two cores at once, the keys in opposite orders: exactly one answers `:1`, and
/// every key has its value.
#[test_case]
fn mset_nx_racing_sets_the_keys_once() {
    setup();
    let cores = cpu_count();
    let keys = one_of(&(0..cores).collect::<Vec<_>>(), "msetnx-race");
    let back: Vec<Vec<u8>> = keys.iter().rev().cloned().collect();
    let mut sh = Shared::new();
    let mut wins = [0; 2];
    for round in 0..20 {
        let r = Remote::start(1 + round % (cores - 1), vec![msetnx(&back, b"remote")]);
        // Every other round the remote one is on its way, its check holding this core's key: it must win.
        let ahead = round % 2 == 1;
        while ahead && !r.done() && jobs_on(0).holds == 0 {
            drive(&mut [], &mut sh, 1);
        }
        let mut cl = vec![Client::small(msetnx(&keys, b"local"))];
        until(&mut cl, &mut sh, "both", |cl| r.done() && one_reply(&cl[0].out));
        let local = cl[0].out == int(1);
        assert_eq!(cl[0].out, int(usize::from(local)), "round {round}");
        assert_eq!(r.replies()[0], int(usize::from(!local)), "round {round}: not exactly one of them set the keys");
        assert!(!(ahead && local), "round {round}: set over the other one's hold");
        wins[usize::from(local)] += 1;
        for k in &keys {
            assert_eq!(get(k), bulk(if local { b"local" } else { b"remote" }), "round {round}");
        }
        assert_eq!(ask(&del(&keys), 1), int(cores));
    }
    info!("mset: MSETNX races won by the remote and the local one: {wins:?}");
    assert!(wins[0] >= 10);
    wait_quiet(&mut [], &mut sh);
}

/// MSET, MSETNX and multi-key DEL over the same keys from every core at once: every reply comes (no deadlock), and
/// since the walks pass each other nowhere, every key ends with the same write's value (or none).
fn stress(log: bool, rounds: usize) {
    let _s = log.then(Session::start);
    setup();
    let cores = cpu_count();
    let keys: Vec<Vec<u8>> = (0..cores).flat_map(|c| keys_of(c, 2, "mset-stress")).collect();
    let script = |who: usize| -> Vec<Vec<u8>> {
        let one = |i: usize| {
            let mut ks = keys.clone();
            ks.rotate_left((who * 3 + i) % keys.len());
            let v = format!("{who}.{i}");
            match (i + who) % 4 {
                0 | 1 => mset(&ks, v.as_bytes()),
                2 => msetnx(&ks, v.as_bytes()),
                _ => del(&ks),
            }
        };
        (0..rounds).map(one).collect()
    };
    let mut sh = Shared::new();
    for round in 0..3 {
        let remotes: Vec<&Remote> = (1..cores).map(|c| Remote::start(c, script(c + round))).collect();
        let mut cl: Vec<Client> = (0..2).map(|i| Client::new(script(cores + round + i).concat())).collect();
        let lines = |c: &Client| c.out.iter().filter(|&&b| b == b'\n').count();
        until(&mut cl, &mut sh, "every client", |cl| {
            remotes.iter().all(|r| r.done()) && cl.iter().all(|c| lines(c) >= rounds)
        });
        let n = int(keys.len());
        let ok = |r: &[u8]| r == OK || r == int(0) || r == int(1) || r == n;
        assert!(remotes.iter().flat_map(|r| r.replies()).all(|r| ok(r)));
        assert!(cl.iter().flat_map(|c| c.out.split_inclusive(|&b| b == b'\n')).all(ok));
        wait_quiet(&mut cl, &mut sh);
        let end: Vec<Vec<u8>> = keys.iter().map(|k| get(k)).collect();
        assert!(end.iter().all(|v| *v == end[0]), "round {round}: two walks interleaved: {end:?}");
    }
    let _ = ask(&cmd(&[b"FLUSHALL"]), 1);
}

#[test_case]
fn mset_stress_from_every_core() {
    stress(false, 60);
}

#[test_case]
fn mset_stress_from_every_core_with_the_log() {
    stress(true, 20);
}

// ---------------------------------------------------------------------------------------------------------------------
// The check pass

/// MSETNX whose key exists on the last core only, written there but not durable yet: the holds its checks took on the
/// cores before are all released, nothing is set, and `:0` (it tells of that key) waits for the key's durability.
#[test_case]
fn mset_nx_found_on_the_last_core_waits_for_durability() {
    let _s = Session::start();
    let cores = cpu_count();
    let cb = cores - 1;
    let k = one_of(&(0..cores).collect::<Vec<_>>(), "msetnx-found");
    HOLD[cb].store(true, Ordering::SeqCst);
    let released = total(|s| s.released);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(cmd(&[b"SET", &k[cb], b"v"]))];
    until(&mut cl, &mut sh, "the SET pending", |_| info(cb).held == 1);
    cl.push(Client::small(msetnx(&k, b"no")));
    until(&mut cl, &mut sh, "the check's answer waiting", |_| info(cb).held == 2);
    drive(&mut cl, &mut sh, 100);
    assert!(cl[1].out.is_empty(), "answered before what it saw is durable: {:?}", cl[1].out);
    assert_eq!(jobs_on(cb).holds, 0, "a check that found its key holds it");
    HOLD[cb].store(false, Ordering::SeqCst);
    run_on(cb, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "both", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!((&cl[0].out[..], &cl[1].out[..]), (OK, &int(0)[..]));
    wait_quiet(&mut cl, &mut sh);
    assert_eq!(total(|s| s.released) - released, cores as u64 - 1, "the holds of the cores before");
    for k in &k[..cb] {
        assert_eq!(get(k), NIL, "a refused MSETNX set a key");
    }
}

/// An MSETNX of this core's keys only, behind a DEL's hold on one of them: it waits as a job and runs after the
/// release (the key is gone: `:1`); its arguments outlive the request's bytes. An MSET behind it on the same
/// connection keeps the order.
#[test_case]
fn mset_nx_all_local_waits_behind_a_held_key() {
    setup();
    let me = get_cpu_id();
    let k = keys_of(me, 2, "msetnx-local");
    let other = one_of(&[cpu_count() - 1], "msetnx-local").remove(0);
    set_all(&[k[0].clone(), other.clone()], b"old");
    WALK_GATE[me].store(cpu_count() - 1, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del(&[k[0].clone(), other]))];
    until(&mut cl, &mut sh, "the DEL's hold here", |_| jobs_on(me).holding == 1);
    let mut input = msetnx(&k, &[b'x'; 900]);
    input.extend(cmd(&[b"MSET", &k[1], b"after"]));
    input.extend(cmd(&[b"PING"]).repeat(100));
    cl.push(Client::small(input));
    drive(&mut cl, &mut sh, 100);
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered behind a held key");
    open_gates();
    until(&mut cl, &mut sh, "all", |cl| one_reply(&cl[0].out) && cl[1].out.ends_with(&b"+PONG\r\n".repeat(100)));
    assert!(cl[1].out.starts_with(b":1\r\n+OK\r\n+PONG"), "{:?}", &cl[1].out[..20]);
    assert_eq!(get(&k[0]), bulk(&[b'x'; 900]));
    assert_eq!(get(&k[1]), bulk(b"after"));
    wait_quiet(&mut cl, &mut sh);
    ask(&del(&k), 1);
}

/// On this core: 512-byte SETs until the disk is full (1) or something else stops them (0).
fn fill_disk_here(_: usize) -> u64 {
    for k in keys_of(get_cpu_id(), 500, "mset-fill") {
        let v = value(&k, 0);
        match execute(Op::Set, Args::Key { hash: hasher().hash(&k), key: &k, value: &v, n: 0 }) {
            Ran::Done(Outcome::Ok) => {}
            Ran::Done(Outcome::Err(Fail::DiskFull)) => return 1,
            _ => return 0,
        }
    }
    0
}

/// Core `c`'s table area has no room from now on.
fn fill_disk(c: usize) {
    lsm::TABLE_LIMIT[c].store(1, Ordering::SeqCst);
    let deadline = time::now() + Duration::from_secs(20);
    while run_on(c, fill_disk_here, 0) != Ok(1) {
        assert!(time::now() < deadline, "core {c} never full: {:?}", lsm_info(c));
        drive(&mut [], &mut Shared::new(), 5);
    }
}

/// A full core (2) answers MSETNX's check with the error before any core wrote; one that fills up between the passes
/// refuses the write: core 1's, applied before, stays, and the error reaches the client. Every hold ends.
#[test_case]
fn mset_nx_on_a_full_disk() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = one_of(&[1, 2, 3], "msetnx-full");
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(msetnx(&k, b"v"))];
    until(&mut cl, &mut sh, "the checks held", |_| (1..4).all(|c| jobs_on(c).holding == 1));
    fill_disk(2);
    open_gates();
    until(&mut cl, &mut sh, "the error", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, DISK_FULL);
    wait_quiet(&mut cl, &mut sh);
    assert_eq!((get(&k[0]), get(&k[1]), get(&k[2])), (bulk(b"v"), NIL.to_vec(), NIL.to_vec()));
    let k = one_of(&[1, 2, 3], "msetnx-full-check");
    assert_eq!(run(msetnx(&k, b"v")), DISK_FULL);
    assert_eq!(run(mset(&k[1..2], b"v")), DISK_FULL, "one core's");
    wait_quiet(&mut [], &mut sh);
    for k in &k {
        assert_eq!(get(k), NIL, "a check that failed wrote");
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The apply pass

/// MSETNX stopped between its passes; GETs of a from this core take every credit to core 1 and wait there for the
/// hold: a's write still goes out (its own credits), and everything answers. With `stalled` core 1's remote queue is
/// stalled too (its batch is full and held, a GET of a behind it): the write does not queue there.
fn applies_go_out_past_waiting_requests(stalled: bool) {
    let _s = Session::start();
    let (me, cores) = (get_cpu_id(), cpu_count());
    let (ca, cb) = (1, cores - 1);
    let k = one_of(&[ca, cb], "msetnx-credit");
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(msetnx(&k, b"new"))];
    until(&mut cl, &mut sh, "both checks held", |_| jobs_on(ca).holding == 1 && jobs_on(cb).holding == 1);
    let (n, first) = if stalled {
        HOLD[ca].store(true, Ordering::SeqCst);
        for (i, key) in keys_of(ca, 2, "msetnx-stall").iter().enumerate() {
            cl.push(Client::new(big_set(key, i as u8)));
            until(&mut cl, &mut sh, "a big write there", |_| big_writes(ca, i + 1));
        }
        cl.push(Client::small(cmd(&[b"GET", &k[0]])));
        until(&mut cl, &mut sh, "the GET stalled", |_| info(ca).stalled == 2);
        (1, 3)
    } else {
        let (per, all) = (sh.conn_credit_max() as usize, sh.credit_max() as usize);
        for _ in 0..all.div_ceil(per) + 1 {
            cl.push(Client::small(cmd(&[b"GET", &k[0]]).repeat(per + 2)));
        }
        until(&mut cl, &mut sh, "every credit waiting on a's hold", |_| {
            jobs_on(ca).registered > all && sh_full(all, ca)
        });
        (per + 2, 1)
    };
    open_gates();
    if stalled {
        until(&mut cl, &mut sh, "a's write applied, its sync waiting", |_| info(ca).syncs == 1);
        assert_eq!(info(ca).stalled, 2, "the queue moved: the test is vacuous");
        assert!(cl.iter().all(|c| c.out.is_empty()), "answered with core 1's batch held");
        HOLD[ca].store(false, Ordering::SeqCst);
        run_on(ca, kick_here, 0).expect("run_on");
    }
    let want = bulk(b"new").repeat(n);
    until(&mut cl, &mut sh, "every reply", |cl| {
        cl[..first].iter().all(|c| one_reply(&c.out)) && cl[first..].iter().all(|c| c.out.len() >= want.len())
    });
    assert_eq!(cl[0].out, int(1));
    assert!(cl[1..first].iter().all(|c| c.out == OK));
    assert!(cl[first..].iter().all(|c| c.out == want));
    wait_quiet(&mut cl, &mut sh);
}

/// Every one of `all` requests registered on core `c` besides the hold.
fn sh_full(all: usize, c: usize) -> bool {
    jobs_on(c).jobs >= all
}

#[test_case]
fn mset_nx_writes_go_out_while_every_credit_waits_on_its_hold() {
    applies_go_out_past_waiting_requests(false);
}

#[test_case]
fn mset_nx_writes_do_not_queue_behind_stalled_requests() {
    applies_go_out_past_waiting_requests(true);
}

/// Three MSETNX between their passes, no ordinary credit left, core 1's store full (its flusher held): two writes go
/// out on the applies' credits and park there, the third waits for one; a DEL's syncs to other cores go out all the
/// same (their credits are apart). Once core 1 flushes, all three end on those two credits.
#[test_case]
fn mset_nx_parked_writes_leave_the_syncs_their_credits() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let c = 1;
    let other = one_of(&[2, 3], "msetnx-park-del");
    set_all(&other, b"v");
    let k: Vec<Vec<Vec<u8>>> = (0..3).map(|i| one_of(&[c, 2], &format!("msetnx-park-{i}"))).collect();
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl: Vec<Client> = k.iter().map(|k| Client::small(msetnx(k, &[b'p'; 600]))).collect();
    until(&mut cl, &mut sh, "every check held", |_| jobs_on(c).holding == 3 && jobs_on(2).holding == 3);
    sh.set_sync_max(0);
    cl.push(Client::small(del(&other)));
    until(&mut cl, &mut sh, "the DEL's parts held", |_| jobs_on(2).holding == 4 && jobs_on(3).holding == 1);
    // Its last answer back: only its syncs are left.
    until(&mut cl, &mut sh, "no credit in use", |_| (1..4).all(|c| info(c).held == 0));
    drive(&mut cl, &mut sh, 50);
    lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
    run_on(c, fill_store_here, 0).expect("run_on");
    sh.set_credit_max(0);
    let parked = jobs_stats(c).holds_parked;
    open_gates();
    until(&mut cl, &mut sh, "two writes parked", |_| jobs_stats(c).holds_parked == parked + 2);
    drive(&mut cl, &mut sh, 100);
    assert_eq!((sh.applies_in_use(), jobs_stats(c).holds_parked), (2, parked + 2), "more than the applies' credits");
    assert!(cl.iter().all(|c| c.out.is_empty()));
    sh.set_sync_max(4);
    until(&mut cl, &mut sh, "the DEL", |cl| one_reply(&cl[3].out));
    assert_eq!(cl[3].out, int(2));
    assert!(cl[..3].iter().all(|c| c.out.is_empty()), "answered with its write parked");
    lsm::FLUSH_HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_flusher_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "every MSETNX", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert!(cl[..3].iter().all(|c| c.out == int(1)));
    assert_eq!(sh.applies_in_use(), 0);
    for k in k.iter().flatten() {
        assert_eq!(get(k), bulk(&[b'p'; 600]));
    }
    wait_quiet(&mut cl, &mut sh);
}

/// The writes of an MSETNX on this core go through its hold's job as well: parked here for want of store room, then
/// run once a flush ends.
#[test_case]
fn mset_nx_local_write_parks_and_runs() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = one_of(&[me, 2], "msetnx-lpark");
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(msetnx(&k, &[b'l'; 600]))];
    until(&mut cl, &mut sh, "both checks held", |_| jobs_on(me).holding == 1 && jobs_on(2).holding == 1);
    lsm::FLUSH_HOLD[me].store(true, Ordering::SeqCst);
    fill_store_here(0);
    let parked = jobs_stats(me).holds_parked;
    open_gates();
    until(&mut cl, &mut sh, "the write parked", |_| jobs_stats(me).holds_parked > parked);
    drive(&mut cl, &mut sh, 50);
    assert!(cl[0].out.is_empty() && jobs_on(me).holds == 1);
    lsm::FLUSH_HOLD[me].store(false, Ordering::SeqCst);
    kick_flusher_here(0);
    until(&mut cl, &mut sh, "the MSETNX", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, int(1));
    assert!(k.iter().all(|k| get(k) == bulk(&[b'l'; 600])));
    wait_quiet(&mut cl, &mut sh);
}

/// Core 2 refuses its write (log full) while its remote queue is stalled and its last record is not durable: its hold
/// ends at once, the error waits for that durability like any answer, then reaches the client; core 1's write, before
/// it, stays, core 3's never goes out.
#[test_case]
fn mset_nx_a_refused_write_ends_the_walk() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = 2;
    let k = one_of(&[1, c, 3], "msetnx-refused");
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(msetnx(&k, b"new"))];
    until(&mut cl, &mut sh, "the checks held", |_| (1..4).all(|c| jobs_on(c).holding == 1));
    HOLD[c].store(true, Ordering::SeqCst);
    for (i, key) in keys_of(c, 2, "msetnx-refused-big").iter().enumerate() {
        cl.push(Client::new(big_set(key, i as u8)));
        until(&mut cl, &mut sh, "a big write there", |_| big_writes(c, i + 1));
    }
    FULL[c].store(true, Ordering::SeqCst);
    open_gates();
    until(&mut cl, &mut sh, "the refusal", |_| jobs_on(c).holding == 0 && jobs_on(c).registered == 0);
    drive(&mut cl, &mut sh, 100);
    assert!(cl[0].out.is_empty(), "the error did not wait: {:?}", cl[0].out);
    assert_eq!((jobs_on(c).answers, info(c).stalled), (1, 1));
    FULL[c].store(false, Ordering::SeqCst);
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!(cl[0].out, WAL_FULL);
    assert!(cl[1].out == OK && cl[2].out == OK);
    wait_quiet(&mut cl, &mut sh);
    assert_eq!((get(&k[0]), get(&k[1]), get(&k[2])), (bulk(b"new"), NIL.to_vec(), NIL.to_vec()));
}

/// A core over its memory cap (log off) refuses an MSET's part and an MSETNX's write whole, on every route.
#[test_case]
fn mset_over_the_memory_cap() {
    setup();
    let me = get_cpu_id();
    let c = 1;
    let mut sh = Shared::new();
    let one = keys_of(c, 3, "mset-oom");
    let walk = one_of(&[c, 2], "mset-oom-walk");
    let used = {
        fn here(_: usize) -> u64 {
            crate::kv::with_store(|m| m.active().used() as u64).unwrap_or(0)
        }
        run_on(c, here, 0).expect("run_on") as usize
    };
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut cl = vec![Client::small(msetnx(&walk, &[1; 200]))];
    until(&mut cl, &mut sh, "both checks held", |_| jobs_on(c).holding == 1 && jobs_on(2).holding == 1);
    // Room for the first pair only.
    let old = set_memory_cap(c, used + 150);
    open_gates();
    until(&mut cl, &mut sh, "the refusal", |cl| one_reply(&cl[0].out));
    let single = run(mset(&one, &[2; 40]));
    let walked = run(mset(&walk, &[3; 200]));
    let small = run(mset(&one[..1], b"s"));
    set_memory_cap(c, old);
    assert_eq!((&cl[0].out[..], &single[..], &walked[..], &small[..]), (OOM, OOM, OOM, OK));
    for k in one[1..].iter().chain(&walk) {
        assert_eq!(get(k), NIL);
    }
    wait_quiet(&mut cl, &mut sh);
    ask(&del(&one), 1);
}

/// Where core 1's log fails under an MSETNX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailAt {
    /// Between the passes: the hold is gone when the write comes.
    Between,
    /// While its write waits for store room (every frozen slot waits for its flush).
    StoreRoom,
    /// While its write waits for room in the log's batch.
    BatchRoom,
}

/// Core `c`'s log (another core's, or this one's: its hold is local) fails under an MSETNX: the client gets the error,
/// core 2's write never goes out, every sequencer ends idle; after a restart neither key exists.
fn log_fails(at: FailAt, c: usize) {
    let _s = Session::start();
    let me = get_cpu_id();
    let k = one_of(&[c, 2], "msetnx-fail");
    let v = vec![4u8; if at == FailAt::BatchRoom { super::wal::half_batch() } else { 100 }];
    freeze_at_all(if at == FailAt::StoreRoom { SMALL } else { 16 << 20 });
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(pairs(b"MSETNX", &[(&k[0], &v), (&k[1], b"v")]))];
    until(&mut cl, &mut sh, "both checks held", |_| jobs_on(c).holding == 1 && jobs_on(2).holding == 1);
    HOLD[c].store(true, Ordering::SeqCst);
    let parked = jobs_stats(c).holds_parked;
    match at {
        FailAt::Between => {
            cl.push(Client::small(cmd(&[b"SET", &keys_of(c, 1, "msetnx-fail-x")[0], b"x"])));
            until(&mut cl, &mut sh, "a write to fail", |_| info(c).pending_records == 1);
        }
        FailAt::StoreRoom => {
            lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
            run_on(c, fill_store_here, 0).expect("run_on");
        }
        FailAt::BatchRoom => {
            // A stalled write of the same size gets the next batch or the parked one does; either way both fail.
            for (i, key) in keys_of(c, 2, "msetnx-fail-big").iter().enumerate() {
                cl.push(Client::new(big_set(key, i as u8)));
                until(&mut cl, &mut sh, "a big write there", |_| big_writes(c, i + 1));
            }
        }
    }
    if at != FailAt::Between {
        open_gates();
        until(&mut cl, &mut sh, "the write parked", |_| jobs_stats(c).holds_parked > parked);
    }
    fail_log(c);
    until(&mut cl, &mut sh, "the log failed", |_| info(c).failed);
    if at == FailAt::Between {
        until(&mut cl, &mut sh, "the hold gone", |_| jobs_on(c).holds == 0);
        open_gates();
    }
    until(&mut cl, &mut sh, "every error", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert!(cl.iter().all(|c| c.out == IO), "{:?}", cl.iter().map(|c| c.out.clone()).collect::<Vec<_>>());
    wait_quiet(&mut cl, &mut sh);
    assert_eq!(get(&k[1]), NIL, "the walk went past a failed write");
    drop(cl);
    recover(c);
    assert_eq!(get(&k[0]), NIL);
}

#[test_case]
fn mset_nx_ends_when_a_log_fails_between_its_passes() {
    log_fails(FailAt::Between, 1);
}

#[test_case]
fn mset_nx_ends_when_a_log_fails_under_a_write_parked_for_store_room() {
    log_fails(FailAt::StoreRoom, 1);
}

#[test_case]
fn mset_nx_ends_when_a_log_fails_under_a_write_parked_for_batch_room() {
    log_fails(FailAt::BatchRoom, 1);
}

/// The same on this core, whose log failed and freed the walk's own hold here.
#[test_case]
fn mset_nx_ends_when_this_core_s_log_fails() {
    log_fails(FailAt::Between, get_cpu_id());
    log_fails(FailAt::StoreRoom, get_cpu_id());
}

/// A connection gone between MSETNX's passes sets nothing; gone after core 1's write, it sends no more of them. Both
/// release every hold.
#[test_case]
fn mset_nx_connection_gone_releases_every_hold() {
    let _s = Session::start();
    let me = get_cpu_id();
    for (gate, kept) in [(0, false), (2, true)] {
        let (mut conn, mut sh) = setup();
        let k = one_of(&[1, 2, 3], &format!("msetnx-gone-{gate}"));
        let released = total(|s| s.released);
        let base = info(1).appended;
        APPLY_GATE[me].store(gate, Ordering::SeqCst);
        let ready =
            || (1..4).all(|c| jobs_on(c).holding == 1) && (!kept || (info(1).appended > base && info(1).held == 0));
        feed_then_kill(&mut conn, &mut sh, &msetnx(&k, b"v"), ready, 0);
        drain_dead(&mut conn, &mut sh);
        open_gates();
        wait_quiet(&mut [], &mut sh);
        assert_eq!(total(|s| s.released) - released, 3);
        assert_eq!(get(&k[0]), if kept { bulk(b"v") } else { NIL.to_vec() }, "gate {gate}");
        assert_eq!((get(&k[1]), get(&k[2])), (NIL.to_vec(), NIL.to_vec()), "gate {gate}");
    }
}

/// A write naming a hold that ended, its job reused by another hold, changes nothing and answers the log's error (the
/// only way a hold ends early); the live hold stays. Local and as a request to another core.
#[test_case]
fn mset_nx_a_write_under_a_stale_hold_changes_nothing() {
    setup();
    let key = keys_of(get_cpu_id(), 1, "msetnx-stale").remove(0);
    let seq = SeqKeys::One(hasher().hash(&key));
    let old = take_hold(&seq);
    jobs::unhold(old);
    let live = take_hold(&seq);
    assert_eq!(live.id, old.id, "the job was not reused: the test is vacuous");
    // The lists stay here, where the messages point.
    let far = keys_of(1, 1, "msetnx-stale").remove(0);
    let list = [&key, &far].map(|k| [KeyRef { ptr: k.as_ptr(), len: k.len(), hash: hasher().hash(k) }]);
    let values = [Lent { ptr: b"v".as_ptr(), len: 1 }];
    let write = |keys: &[KeyRef; 1], hold: Hold| {
        let mut m = pairs_message(Op::MSet, keys.as_ptr(), values.as_ptr(), 1, cpu_count());
        m.flags |= APPLY_FLAG;
        m.payload[4] = hold.pack();
        m
    };
    let m = write(&list[0], old);
    assert!(apply_held(&m, Target::Local).is_none(), "a stale hold ran a write");
    assert_eq!(jobs::inspect().holding, 1, "a stale write ended the live hold");
    let m = write(&list[0], live);
    let p = apply_held(&m, Target::Local).expect("the live hold");
    assert!(apply_held(&m, Target::Local).is_none(), "a second write under a hold whose write is not over");
    assert!(matches!(jobs::take(p), Some((Outcome::Held { hold, .. }, _)) if hold == live));
    jobs::unhold(live);
    assert!(jobs::idle() && jobs::inspect().holds == 0);
    assert_eq!(get(&key), bulk(b"v"));
    for hold in [
        Hold { id: jobs::MAX_JOBS as u16, epoch: 0xdead_beef },
        Hold { id: 0, epoch: 1 },
        Hold { id: u16::MAX, epoch: 0 },
    ] {
        let m = write(&list[1], hold);
        let reply = block_on(reactor::request(1, m)).expect("request");
        assert!(matches!(Outcome::from_reply(1, &reply), Outcome::Err(Fail::WalIo)));
    }
    assert_eq!(get(&far), NIL);
    ask(&del(&[key]), 1);
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer)

/// Where MSETNX over cores 1, 2 and 3 is when its connection dies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gone {
    /// Its check waits on core 2 behind another write's hold.
    CheckWaiting,
    /// Its write is parked on core 2 for store room, core 1's applied.
    WriteParked,
    /// Every write applied, core 2's not durable: its sync waits.
    Syncing,
    /// Its check found its key on core 3, written but not durable: the `:0` waits.
    Found,
}

/// On this core: holds the key `arg` points to (`&[u8]`); the hold, packed.
pub(super) fn hold_here(arg: usize) -> u64 {
    // SAFETY: `arg` is the caller's `&[u8]`, alive until `run_on` returned.
    let key = unsafe { *(arg as *const &[u8]) };
    take_hold(&SeqKeys::One(hasher().hash(key))).pack()
}

pub(super) fn unhold_here(hold: usize) -> u64 {
    jobs::unhold(Hold::unpack(hold as u64));
    0
}

/// A connection that dies in any phase keeps what it holds until its request in flight ended, sends nothing more that
/// writes, then releases every hold it took (and only those): core by core, its writes are there whole or not at all.
fn connection_gone(at: Gone) {
    let _s = Session::start();
    freeze_at_all(if at == Gone::WriteParked { SMALL } else { 16 << 20 });
    let (mut conn, mut sh) = setup();
    let k = one_of(&[1, 2, 3], &format!("msetnx-gone-{at:?}"));
    let v = [b'g'; 600];
    let released = total(|s| s.released);
    let holds = |c: usize| jobs_stats(c).holds;
    let (holds3, appended3) = (holds(3), info(3).appended);
    let mut cl = Vec::new();
    let mut other = 0;
    match at {
        Gone::CheckWaiting => {
            let key: &[u8] = &k[1];
            other = run_on(2, hold_here, &key as *const &[u8] as usize).expect("run_on") as usize;
        }
        Gone::WriteParked => {
            lsm::FLUSH_HOLD[2].store(true, Ordering::SeqCst);
            run_on(2, fill_store_here, 0).expect("run_on");
        }
        Gone::Syncing => HOLD[2].store(true, Ordering::SeqCst),
        Gone::Found => {
            HOLD[3].store(true, Ordering::SeqCst);
            cl.push(Client::small(cmd(&[b"SET", &k[2], b"old"])));
            until(&mut cl, &mut sh, "the SET pending", |_| info(3).held == 1);
        }
    }
    let parked = jobs_stats(2).holds_parked;
    let there = || match at {
        Gone::CheckWaiting => jobs_on(1).holding == 1 && jobs_on(2).registered == 2,
        Gone::WriteParked => jobs_on(1).holding == 1 && jobs_stats(2).holds_parked > parked,
        Gone::Syncing => info(2).syncs == 1,
        Gone::Found => info(3).held == 2,
    };
    feed_then_kill(&mut conn, &mut sh, &msetnx(&k, &v), there, 100);
    assert!(there(), "{at:?}: a dead connection went on before its request in flight ended");
    assert_eq!(jobs_on(1).holding, 1, "{at:?}: core 1's hold ended early");
    match at {
        Gone::CheckWaiting => {
            run_on(2, unhold_here, other).expect("run_on");
        }
        Gone::WriteParked => {
            lsm::FLUSH_HOLD[2].store(false, Ordering::SeqCst);
            run_on(2, kick_flusher_here, 0).expect("run_on");
        }
        Gone::Syncing | Gone::Found => {
            let c = if at == Gone::Found { 3 } else { 2 };
            HOLD[c].store(false, Ordering::SeqCst);
            run_on(c, kick_here, 0).expect("run_on");
        }
    }
    drain_dead(&mut conn, &mut sh);
    until(&mut cl, &mut sh, "the SET", |cl| cl.iter().all(|c| c.out == OK));
    wait_quiet(&mut cl, &mut sh);
    // `CheckWaiting`: core 1's, core 2's (its check still ran) and the test's own.
    let ended = if at == Gone::Found { 2 } else { 3 };
    assert_eq!(total(|s| s.released) - released, ended, "{at:?}");
    if at == Gone::CheckWaiting {
        assert_eq!(holds(3), holds3, "a dead connection's check went on to core 3");
    }
    if matches!(at, Gone::CheckWaiting | Gone::WriteParked) {
        assert_eq!(info(3).appended, appended3, "{at:?}: a dead connection's write went on to core 3");
    }
    let new = bulk(&v);
    let want: [&[u8]; 3] = match at {
        Gone::CheckWaiting => [NIL, NIL, NIL],
        Gone::WriteParked => [&new, &new, NIL],
        Gone::Syncing => [&new, &new, &new],
        Gone::Found => [NIL, NIL, b"$3\r\nold\r\n"],
    };
    for (k, want) in k.iter().zip(want) {
        assert!(get(k) == want, "{at:?}: {}", alloc::string::String::from_utf8_lossy(k));
    }
}

#[test_case]
fn mset_nx_connection_gone_with_its_check_waiting() {
    connection_gone(Gone::CheckWaiting);
}

#[test_case]
fn mset_nx_connection_gone_with_its_write_parked() {
    connection_gone(Gone::WriteParked);
}

#[test_case]
fn mset_nx_connection_gone_with_its_sync_waiting() {
    connection_gone(Gone::Syncing);
}

#[test_case]
fn mset_nx_connection_gone_with_its_found_key_not_durable() {
    connection_gone(Gone::Found);
}

/// Two MSETNX over the same keys, the second certain to be waiting behind the first's checks: if the first goes on it
/// sets the keys and the second answers `:0`; if its connection dies the second sets them all.
fn second_msetnx_behind_the_first(dies: bool, log: bool) {
    let _s = log.then(Session::start);
    let (mut conn, mut sh) = setup();
    let me = get_cpu_id();
    let k = one_of(&[1, 2, 3], &format!("msetnx-second-{dies}"));
    APPLY_GATE[me].store(0, Ordering::SeqCst);
    let second = core::cell::Cell::new(None);
    let waiting = || {
        if !(1..4).all(|c| jobs_on(c).holding == 1) {
            return false;
        }
        if second.get().is_none() {
            second.set(Some(Remote::start(2, vec![msetnx(&k, b"second")])));
        }
        jobs_on(1).registered == 2
    };
    let mut cl = Vec::new();
    if dies {
        feed_then_kill(&mut conn, &mut sh, &msetnx(&k, b"first"), waiting, 0);
        drain_dead(&mut conn, &mut sh);
    } else {
        cl.push(Client::small(msetnx(&k, b"first")));
        until(&mut cl, &mut sh, "the second one waiting", |_| waiting());
        assert!(!second.get().is_some_and(Remote::done), "answered before the first one ended");
    }
    open_gates();
    let r = second.get().expect("started");
    until(&mut cl, &mut sh, "both", |cl| r.done() && cl.iter().all(|c| one_reply(&c.out)));
    assert!(cl.iter().all(|c| c.out == int(1)));
    assert_eq!(r.replies()[0], int(usize::from(dies)));
    for k in &k {
        assert_eq!(get(k), bulk(if dies { b"second" } else { b"first" }));
    }
    wait_quiet(&mut cl, &mut sh);
    assert_eq!(ask(&del(&k), 1), int(3));
}

#[test_case]
fn mset_nx_waiting_behind_another_finds_its_keys() {
    second_msetnx_behind_the_first(false, false);
    second_msetnx_behind_the_first(false, true);
}

#[test_case]
fn mset_nx_waiting_behind_one_whose_connection_dies_sets_the_keys() {
    second_msetnx_behind_the_first(true, false);
    second_msetnx_behind_the_first(true, true);
}

/// An MSETNX from every core at once with the log on, each over keys of its own on every core and one key they share
/// on the last: exactly one answers `:1` and all its keys are set, the shared one with its value; the others, refused
/// at the end of their walk, set none.
#[test_case]
fn mset_nx_racing_over_one_shared_key_sets_one_whole() {
    let _s = Session::start();
    let cores = cpu_count();
    let all: Vec<usize> = (0..cores).collect();
    let shared = one_of(&[cores - 1], "msetnx-shared").remove(0);
    let own: Vec<Vec<Vec<u8>>> = all.iter().map(|w| one_of(&all, &format!("msetnx-own-{w}"))).collect();
    let req = |w: usize| {
        let mut ks = own[w].clone();
        ks.insert(w, shared.clone());
        msetnx(&ks, format!("by{w}").as_bytes())
    };
    let mut sh = Shared::new();
    let mut wins = vec![0; cores];
    for round in 0..12 {
        let remotes: Vec<&Remote> = (1..cores).map(|w| Remote::start(w, vec![req(w)])).collect();
        drive(&mut [], &mut sh, round % 4);
        let mut cl = vec![Client::small(req(0))];
        until(&mut cl, &mut sh, "every MSETNX", |cl| remotes.iter().all(|r| r.done()) && one_reply(&cl[0].out));
        let replies: Vec<&[u8]> =
            core::iter::once(&cl[0].out[..]).chain(remotes.iter().map(|r| &r.replies()[0][..])).collect();
        assert!(replies.iter().all(|r| *r == int(0) || *r == int(1)), "round {round}: {replies:?}");
        let won: Vec<usize> = all.iter().copied().filter(|&w| replies[w] == int(1)).collect();
        assert_eq!(won.len(), 1, "round {round}: {replies:?}");
        wins[won[0]] += 1;
        assert_eq!(get(&shared), bulk(format!("by{}", won[0]).as_bytes()), "round {round}");
        for (w, keys) in own.iter().enumerate() {
            let want = if w == won[0] { bulk(format!("by{w}").as_bytes()) } else { NIL.to_vec() };
            assert!(keys.iter().all(|k| get(k) == want), "round {round}: {w}'s keys, {} won", won[0]);
        }
        wait_quiet(&mut cl, &mut sh);
        let mut gone = own[won[0]].clone();
        gone.push(shared.clone());
        assert_eq!(ask(&del(&gone), 1), int(cores + 1));
    }
    info!("mset: races over a shared key won per core: {wins:?}");
}

/// `:0` tells of a key whose write is not durable yet, so it waits for that write on every route: found on this core
/// by an MSETNX of this core's keys, and by a walk's first check (which then goes to no other core); found on the one
/// other core that owns every key.
#[test_case]
fn mset_nx_found_reply_waits_for_durability_on_every_route() {
    let _s = Session::start();
    let me = get_cpu_id();
    for (what, c, on) in [("local", me, vec![me, me]), ("walk", me, vec![me, 2]), ("remote", 1, vec![1, 1])] {
        // The key that exists is named last.
        let mut k = keys_of(c, 2, &format!("msetnx-dur-{what}"));
        k.reverse();
        if on[1] != c {
            k[0] = one_of(&on[1..], &format!("msetnx-dur-{what}")).remove(0);
        }
        let holds2 = jobs_stats(2).holds;
        HOLD[c].store(true, Ordering::SeqCst);
        let ran = executed(c);
        let mut sh = Shared::new();
        let mut cl = vec![Client::small(cmd(&[b"SET", &k[1], b"v"]))];
        until(&mut cl, &mut sh, "the SET applied", |_| executed(c) == ran + 1 && info(c).pending_records == 1);
        cl.push(Client::small(msetnx(&k, b"no")));
        until(&mut cl, &mut sh, "the check run", |_| executed(c) == ran + 2);
        drive(&mut cl, &mut sh, 200);
        assert!(cl.iter().all(|c| c.out.is_empty()), "{what}: answered before what it saw is durable");
        HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_here, 0).expect("run_on");
        until(&mut cl, &mut sh, "both", |cl| cl.iter().all(|c| one_reply(&c.out)));
        assert_eq!((&cl[0].out[..], &cl[1].out[..]), (OK, &int(0)[..]), "{what}");
        assert_eq!(get(&k[0]), NIL, "{what}: a refused MSETNX set a key");
        assert_eq!(jobs_stats(2).holds, holds2, "{what}: the walk went on after a found key");
        wait_quiet(&mut cl, &mut sh);
    }
}

/// The largest MSET a request can carry, exactly `MAX_FRAME` bytes with as many pairs as fit (its record is the
/// largest an MSET makes): all on this core, all on another, and a walk with all but one there. One record, whole
/// after a restart.
#[test_case]
fn mset_of_the_largest_request() {
    const PAIRS: usize = 511;
    let _s = Session::start();
    let me = get_cpu_id();
    for (what, c, others) in [("local", me, 0), ("remote", 1, 0), ("walk", 1, 1)] {
        let mut keys = keys_of(c, PAIRS - others, "mset-max");
        keys.extend(keys_of(2, others, "mset-max"));
        // `$n\r\n...\r\n` twice per pair, the values' lengths of five digits.
        let head = format!("*{}\r\n$4\r\nMSET\r\n", 1 + 2 * PAIRS);
        let key_bytes: usize = keys.iter().map(|k| format!("${}\r\n", k.len()).len() + k.len() + 2).sum();
        let room = MAX_FRAME - head.len() - key_bytes - PAIRS * 10;
        let len = |i: usize| room / PAIRS + usize::from(i < room % PAIRS);
        assert!((10_000..100_000).contains(&len(0)));
        let mut input = Vec::with_capacity(MAX_FRAME);
        input.extend_from_slice(head.as_bytes());
        for (i, k) in keys.iter().enumerate() {
            input.extend_from_slice(format!("${}\r\n", k.len()).as_bytes());
            input.extend_from_slice(k);
            input.extend_from_slice(format!("\r\n${}\r\n", len(i)).as_bytes());
            input.resize(input.len() + len(i), i as u8);
            input.extend_from_slice(b"\r\n");
        }
        assert_eq!(input.len(), MAX_FRAME, "{what}");
        let before = info(c).appended;
        assert_eq!(run(input), OK, "{what}");
        assert_eq!(info(c).appended, before + 1, "{what}: not one record");
        for restarted in [false, true] {
            if restarted {
                recover(c);
            }
            let mut exists: Vec<&[u8]> = vec![b"EXISTS"];
            exists.extend(keys.iter().map(|k| &k[..]));
            assert_eq!(run(cmd(&exists)), int(PAIRS), "{what}, restarted {restarted}");
            for i in [0, 1, PAIRS / 2, PAIRS - 2, PAIRS - 1] {
                assert!(get(&keys[i]) == bulk(&vec![i as u8; len(i)]), "{what}, restarted {restarted}: pair {i}");
            }
        }
        wait_quiet(&mut [], &mut Shared::new());
        assert_eq!(ask(&cmd(&[b"FLUSHALL"]), 1), OK);
    }
}

/// Core 1's log fails with more DBSIZEs there than scan slots (its readers held), one stalled at its queue's head, and
/// an MSET's part behind it. Once the scans go on every command ends: the part with the error, its walk nowhere else.
#[test_case]
fn mset_part_behind_a_stalled_scan_ends_when_its_owner_log_fails() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let c = 1;
    let k = one_of(&[c, 2], "mset-scan");
    set_all(&k, b"old");
    flush_all();
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    HOLD[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(cmd(&[b"SET", &keys_of(c, 1, "mset-scan-x")[0], b"x"]))];
    until(&mut cl, &mut sh, "a write to fail", |_| info(c).held == 1);
    cl.extend((0..8).map(|_| Client::small(cmd(&[b"DBSIZE"]))));
    until(&mut cl, &mut sh, "scans stalled", |_| info(c).stalled == 4);
    cl.push(Client::small(mset(&k, b"new")));
    until(&mut cl, &mut sh, "the part behind them", |_| info(c).stalled == 5);
    fail_log(c);
    until(&mut cl, &mut sh, "the log failed", |_| info(c).failed);
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert_eq!(cl[0].out, IO);
    assert_eq!(cl[9].out, IO);
    assert_eq!(get(&k[1]), bulk(b"old"), "the walk went past a failed part");
    wait_quiet(&mut cl, &mut sh);
}

/// Where the second of two writes of nearly the largest record waits while the first fills core 1's batch.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Second {
    /// A plain remote request, in the stalled queue.
    Stalled,
    /// A walk's part, parked with its hold.
    Parked,
}

/// On this core: every block buffer the pool can have, except `free`, taken; the list's address for
/// [`give_pages_here`].
fn take_pages_here(free: usize) -> u64 {
    let all = BLOCK_CAP_CHUNKS * SizeClass::Block.per_chunk();
    dma::ensure_carved(SizeClass::Block, all).expect("memory for the whole pool");
    let mut held = Vec::with_capacity(all);
    while let Ok(b) = dma::alloc(SizeClass::Block) {
        held.push(b);
    }
    held.truncate(held.len() - free);
    Box::into_raw(Box::new(held)) as u64
}

fn give_pages_here(list: usize) -> u64 {
    // SAFETY: the address `take_pages_here` returned on this core, given back once.
    drop(unsafe { Box::from_raw(list as *mut Vec<DmaBuf>) });
    0
}

/// Two writes of nearly the largest record from this core to core 1: the second gets the batch emptied by sealing the
/// first one's, before the first is submitted. The pool holds both and what the writes need to go out (PRP lists), so
/// both succeed and the log stays up; also while core 1 flushes a store (`flush`), whose pages come from the same pool.
/// With the pool nearly empty (`short`), the second finds too few pages, leaves them all to the first one's I/O and
/// runs when that ended.
fn two_of_the_largest_records(second: Second, flush: bool, short: bool) {
    let _s = Session::start();
    let c = 1;
    let k = keys_of(c, 2, "mset-two");
    let small = keys_of(2, 1, "mset-two-o").remove(0);
    let v = vec![0x5Au8; MAX_VALUE - 256];
    let old = keys_of(c, 40, "mset-two-f");
    if flush {
        set_all(&old, &[b'f'; 512]);
        lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
        assert_eq!(run_on(c, freeze_now_here, 0), Ok(1));
    }
    HOLD[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(cmd(&[b"SET", &k[0], &v]))];
    until(&mut cl, &mut sh, "the first applied", |_| info(c).held == 1);
    let parked = jobs_stats(c).holds_parked;
    match second {
        Second::Stalled => {
            cl.push(Client::new(cmd(&[b"SET", &k[1], &v])));
            until(&mut cl, &mut sh, "the second stalled", |_| info(c).stalled == 1);
        }
        Second::Parked => {
            cl.push(Client::new(pairs(b"MSET", &[(&small, b"s"), (&k[1], &v)])));
            until(&mut cl, &mut sh, "the second parked", |_| jobs_stats(c).holds_parked == parked + 1);
        }
    }
    let held = short.then(|| run_on(c, take_pages_here, 300).expect("run_on") as usize);
    let batches = info(c).stats.batches;
    if flush {
        lsm::FLUSH_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
    }
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "both replies", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert!(cl.iter().all(|c| c.out == OK), "{second:?}: {:?} {:?}", cl[0].out, cl[1].out);
    let i = info(c);
    assert!(!i.failed && i.stats.batches >= batches + 2, "{second:?}: {i:?}");
    if let Some(held) = held {
        run_on(c, give_pages_here, held).expect("run_on");
    }
    wait_quiet(&mut cl, &mut sh);
    for k in &k {
        assert_eq!(run(cmd(&[b"STRLEN", k])), int(v.len()), "{second:?}");
    }
    if flush {
        until(&mut [], &mut sh, "the flush", |_| lsm_info(c).frozen == 0);
        assert!(!lsm_info(c).broken, "{second:?}: the engine broke");
        assert_eq!(get(&old[0]), bulk(&[b'f'; 512]));
    }
}

#[test_case]
fn mset_two_largest_records_the_second_stalled() {
    two_of_the_largest_records(Second::Stalled, false, false);
}

#[test_case]
fn mset_two_largest_records_the_second_parked() {
    two_of_the_largest_records(Second::Parked, false, false);
}

#[test_case]
fn mset_two_largest_records_during_a_flush() {
    two_of_the_largest_records(Second::Stalled, true, false);
    two_of_the_largest_records(Second::Parked, true, false);
}

#[test_case]
fn mset_two_largest_records_with_the_pool_nearly_empty() {
    two_of_the_largest_records(Second::Stalled, false, true);
    two_of_the_largest_records(Second::Parked, false, true);
}

/// An MSETNX of one other core's keys, looked up in its tables, whose record needs nearly a whole batch, under steady
/// small writes there: it runs when it gets a batch, with the table states it has read, not after reading them again.
#[test_case]
fn mset_nx_large_over_tables_is_not_starved_by_small_writes() {
    let _s = Session::start();
    let c = 1;
    set_all(&keys_of(c, 40, "mset-nx-big-t"), &[b't'; 512]);
    flush_all();
    let k = keys_of(c, 40, "mset-nx-big");
    let v = vec![b'n'; (MAX_VALUE - 8192) / k.len()];
    let mut sh = Shared::new();
    start_stream(c);
    let mut cl = vec![Client::new(msetnx(&k, &v))];
    until(&mut cl, &mut sh, "the MSETNX", |cl| one_reply(&cl[0].out));
    stop_stream(&mut cl, &mut sh);
    assert_eq!(cl[0].out, int(1));
    assert_eq!(get(&k[39]), bulk(&v));
    wait_quiet(&mut cl, &mut sh);
}

/// The same, step by step: the MSETNX parks after its table reads and runs when the batch is sealed, with no reader
/// (all held).
#[test_case]
fn mset_nx_parked_after_its_reads_runs_without_reading_again() {
    let _s = Session::start();
    let c = 1;
    let k = keys_of(c, 40, "mset-nx-known");
    set_all(&k, b"old");
    flush_all();
    assert_eq!(run(del(&k)), int(k.len()));
    flush_all();
    let v = vec![b'n'; half_batch() / k.len()];
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    HOLD[c].store(true, Ordering::SeqCst);
    let reads = jobs_stats(c).reads;
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(msetnx(&k, &v))];
    until(&mut cl, &mut sh, "the reads queued", |_| jobs_stats(c).reads == reads + 1);
    assert_eq!(run_on(c, half_fill_batch_here, 0), Ok(1));
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    until(&mut cl, &mut sh, "the MSETNX parked", |_| jobs_on(c).parked == 1);
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "the MSETNX", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, int(1));
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    assert_eq!(get(&k[39]), bulk(&v));
    wait_quiet(&mut cl, &mut sh);
}

/// A one-key job parked after its table read (an APPEND, its batch filled meanwhile) reads the table again when it
/// runs: the value it appends to is not lost.
#[test_case]
fn mset_a_parked_one_key_job_reads_its_table_again() {
    let _s = Session::start();
    let c = 1;
    let k = keys_of(c, 1, "mset-one-job").remove(0);
    set_all(core::slice::from_ref(&k), b"base");
    flush_all();
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    HOLD[c].store(true, Ordering::SeqCst);
    let v = vec![b'a'; half_batch()];
    let reads = jobs_stats(c).reads;
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(cmd(&[b"APPEND", &k, &v]))];
    until(&mut cl, &mut sh, "the read queued", |_| jobs_stats(c).reads == reads + 1);
    assert_eq!(run_on(c, half_fill_batch_here, 0), Ok(1));
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    until(&mut cl, &mut sh, "the APPEND parked", |_| jobs_on(c).parked == 1);
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    until(&mut cl, &mut sh, "the APPEND", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, int(v.len() + 4));
    assert!(get(&k) == bulk(&[b"base", &v[..]].concat()));
    wait_quiet(&mut cl, &mut sh);
}

/// A large value in a table is read in several commands: exact, on this core and on another, without the cache.
#[test_case]
fn mset_large_values_read_back_from_tables() {
    let _s = Session::start();
    let mut kv = Vec::new();
    for c in [get_cpu_id(), 1] {
        run_on(c, set_no_cache_here, 0).expect("run_on");
        // Around one command's bytes (the block adds a header and the key), and several commands.
        for (i, len) in [(512 << 10) - 4096, 512 << 10, (512 << 10) + 1, half_batch()].into_iter().enumerate() {
            let k = keys_of(c, 4, "mset-large").remove(i);
            let v: Vec<u8> = (0..len).map(|b| (b as u8).wrapping_mul(31) ^ (b >> 12) as u8 ^ i as u8).collect();
            assert_eq!(run(cmd(&[b"SET", &k, &v])), OK);
            kv.push((k, v));
        }
    }
    flush_all();
    for (k, v) in &kv {
        assert!(get(k) == bulk(v), "a value of {} bytes", v.len());
    }
}

pub(super) fn set_no_cache_here(_: usize) -> u64 {
    lsm::set_cache_here(0);
    0
}

/// MSETNX's check on the last core refuses when that core's log failed or its engine broke: no key is set on the
/// cores before it.
#[test_case]
fn mset_nx_check_sees_a_failed_log_and_a_broken_engine() {
    for broken in [false, true] {
        let _s = Session::start();
        let c = cpu_count() - 1;
        let k = one_of(&[1, c], "mset-nx-dead");
        if broken {
            assert_eq!(run_on(c, break_engine_here, 0), Ok(1));
        } else {
            HOLD[c].store(true, Ordering::SeqCst);
            let mut sh = Shared::new();
            let mut cl = vec![Client::small(cmd(&[b"SET", &keys_of(c, 1, "mset-nx-dead-x")[0], b"x"]))];
            until(&mut cl, &mut sh, "a write to fail", |_| info(c).held == 1);
            fail_log(c);
            until(&mut cl, &mut sh, "its error", |cl| one_reply(&cl[0].out));
        }
        let applied = jobs_stats(1).holds;
        assert_eq!(run(msetnx(&k, b"v")), if broken { TABLE_IO } else { IO }, "broken {broken}");
        assert_eq!(jobs_stats(1).holds, applied + 1, "broken {broken}: the first core's check did not run");
        assert_eq!(get(&k[0]), NIL, "broken {broken}: a key was set");
        wait_quiet(&mut [], &mut Shared::new());
    }
}

pub(super) fn break_engine_here(_: usize) -> u64 {
    lsm::break_here();
    1
}

/// Block buffers of this core in use.
fn pages_in_use_here(_: usize) -> u64 {
    dma::reclaim(SizeClass::Block);
    dma::stats(SizeClass::Block).map_or(0, |s| (s.carved - s.free_local) as u64)
}

/// Values in blocks of 128, 129 and 257 pages, read from a table in one, two and three commands (no cache): exact.
/// A command failing in the middle answers with the error, gives the pages back and leaves the readers working.
#[test_case]
fn mset_table_blocks_read_in_pieces() {
    let _s = Session::start();
    for c in [get_cpu_id(), 1] {
        run_on(c, set_no_cache_here, 0).expect("run_on");
        lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
        let keys = keys_of(c, 3, "mset-pieces");
        let value = |pages: usize| -> Vec<u8> {
            // The entry's and the block's own bytes take less than the 2 KiB left.
            (0..pages * 4096 - 2048).map(|b| (b as u8).wrapping_mul(31) ^ (b >> 12) as u8).collect()
        };
        let blocks = [(128, 1), (129, 2), (257, 3)];
        for (k, (pages, _)) in keys.iter().zip(blocks) {
            assert_eq!(run(cmd(&[b"SET", k, &value(pages)])), OK);
        }
        flush_all();
        wait_quiet(&mut [], &mut Shared::new());
        for (k, (pages, commands)) in keys.iter().zip(blocks) {
            let before = lsm::PIECES[c].load(Ordering::SeqCst);
            assert!(get(k) == bulk(&value(pages)), "core {c}: a block of {pages} pages");
            assert_eq!(lsm::PIECES[c].load(Ordering::SeqCst) - before, commands, "core {c}: {pages} pages");
        }
        let used = run_on(c, pages_in_use_here, 0);
        // More failures than readers.
        for _ in 0..lsm::READERS + lsm::SHORT_READERS + 1 {
            lsm::PIECE_FAIL[c].store(true, Ordering::SeqCst);
            assert_eq!(get(&keys[2]), TABLE_IO, "core {c}");
            assert!(!lsm::PIECE_FAIL[c].load(Ordering::SeqCst));
            assert_eq!(run_on(c, pages_in_use_here, 0), used, "core {c}: pages kept after a failed read");
        }
        assert!(get(&keys[2]) == bulk(&value(257)), "core {c}: after the failures");
    }
}

/// No memory for the pool of core 1 to grow past its boot chunks: a record that would never get its pages is refused
/// with an OOM error at once, also under steady small writes and as a walk's part; one that fits goes on, and the
/// log stays up.
#[test_case]
fn mset_a_record_the_pool_cannot_grow_for_is_refused() {
    let _s = Session::start();
    let c = 1;
    let k = keys_of(c, 2, "mset-noframe");
    let other = keys_of(2, 1, "mset-noframe-o").remove(0);
    let limit = wal::POOL_RESERVE.next_multiple_of(SizeClass::Block.per_chunk());
    let most = (limit - wal::POOL_RESERVE - wal::KEEP_PAGES) * (4096 - ::wal::SECTOR_HEADER_LEN);
    dma::CARVE_LIMIT[c].store(limit, Ordering::SeqCst);
    assert_eq!(run(cmd(&[b"SET", &k[0], &vec![b'f'; most - 256]])), OK);
    assert_eq!(run(cmd(&[b"SET", &k[1], &vec![b'n'; most + 1]])), OOM);
    let huge = vec![b'h'; MAX_VALUE - 256];
    start_stream(c);
    let mut sh = Shared::new();
    let walk = pairs(b"MSET", &[(&other, b"o"), (&k[1], &huge)]);
    let mut cl = vec![Client::new(cmd(&[b"SET", &k[1], &huge])), Client::new(walk)];
    until(&mut cl, &mut sh, "the refusals", |cl| cl.iter().all(|c| one_reply(&c.out)));
    assert!(cl.iter().all(|c| c.out == OOM), "{:?} {:?}", cl[0].out, cl[1].out);
    stop_stream(&mut cl, &mut sh);
    wait_quiet(&mut cl, &mut sh);
    assert_eq!(get(&k[1]), NIL);
    dma::CARVE_LIMIT[c].store(0, Ordering::SeqCst);
    assert_eq!(run(cmd(&[b"SET", &k[1], &huge])), OK);
    assert!(!info(c).failed);
}
