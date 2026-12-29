//! In-QEMU tests of the shared device flush (`nvme::group`, roadmap 7.5b, ADR 0011) under the WAL: cores' batches
//! share flushes, no reply leaves before a flush submitted after its batch was written, a failed group flush fails
//! exactly the cores that waited for it, and a core stopping while it leads still releases the others. The held
//! phases use the APs only: the BSP's `block_on` does not return while one of its flushes is joined (`reactor::LoopHold`), so a BSP flush
//! held until the test gives a permit would stall the test itself.

use alloc::{boxed::Box, vec, vec::Vec};
use core::{
    future::{Future, poll_fn},
    pin::{Pin, pin},
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    task::Poll,
};

use super::{
    cmd, keys_of,
    wal::{Client, Session, drive, drive_until, info, recover, stop_here},
};
use crate::{
    cpu::{cpu_count, smp::call::MAX_CPUS},
    drivers::nvme::{
        group::{self, FAIL_NEXT, GroupStats, HELD, HOLD_UNTIL, PERMITS, SCAN_ONCE},
        storage,
    },
    kv::server::Shared,
    reactor::{self, block_on, spawn_on},
    run_on,
    time::{self, Duration},
};

fn stats_here(arg: usize) -> u64 {
    // SAFETY: `arg` is the caller's `GroupStats`, which it reads only after `run_on` returned.
    unsafe { *(arg as *mut GroupStats) = group::stats() };
    1
}

/// Core `c`'s group counters.
fn stats(c: usize) -> GroupStats {
    let mut s = GroupStats::default();
    run_on(c, stats_here, &mut s as *mut GroupStats as usize).expect("run_on");
    s
}

fn sum(f: impl Fn(&GroupStats) -> u64) -> u64 {
    (0..cpu_count()).map(|c| f(&stats(c))).sum()
}

/// A client writing `n` SETs (pipelined) to keys of core `c`.
fn writer(c: usize, n: usize, tag: &str) -> Client {
    let mut input = Vec::new();
    for k in keys_of(c, n, tag) {
        input.extend(cmd(&[b"SET", &k, b"v"]));
    }
    Client::new(input)
}

fn replies(cl: &Client) -> usize {
    cl.out.windows(2).filter(|w| w == b"\r\n").count()
}

/// Waits (driving the clients) until the leaders holding a flush are `n`.
fn wait_held(cl: &mut [Client], sh: &mut Shared, n: u32) {
    drive_until(cl, sh, "a held group flush", |_| HELD.load(Ordering::SeqCst) == n);
}

/// The test's APs: 1..cores (the BSP stays out of held flushes, module docs).
fn aps() -> Vec<usize> {
    assert!(cpu_count() >= 3, "the group tests need 3 cores");
    (1..cpu_count()).collect()
}

/// Writes on every core at once (pipelined, many batches each) complete with fewer device flushes than batches.
#[test_case]
fn group_writes_on_every_core_share_device_flushes() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let cores = cpu_count();
    let before: Vec<_> = (0..cores).map(|c| info(c).stats.batches).collect();
    let (led0, joins0) = (sum(|s| s.led), sum(|s| s.joins));
    let mut sh = Shared::new();
    // Each client pipelines 400 SETs to one core: every core commits many batches while the others do.
    let mut cl: Vec<Client> = (0..cores)
        .map(|c| {
            let mut input = Vec::new();
            for k in keys_of(c, 400, "group-share") {
                input.extend(cmd(&[b"SET", &k, b"some value of a few bytes"]));
            }
            Client::new(input)
        })
        .collect();
    drive_until(&mut cl, &mut sh, "every SET answered", |cl| cl.iter().all(|c| replies(c) == 400));
    for c in &cl {
        assert!(c.out.chunks(5).all(|r| r == b"+OK\r\n"), "a SET failed");
    }
    let batches: Vec<u64> = (0..cores).map(|c| info(c).stats.batches - before[c]).collect();
    let (led, joins) = (sum(|s| s.led) - led0, sum(|s| s.joins) - joins0);
    let total: u64 = batches.iter().sum();
    info!("group test: {total} batches ({batches:?}), {joins} joins, {led} device flushes");
    assert!(batches.iter().filter(|&&b| b > 0).count() >= 2, "fewer than 2 cores wrote: {batches:?}");
    assert!(joins >= total, "every batch joins a flush: {joins} joins, {total} batches");
    assert!(led < total, "no flush was shared: {led} device flushes for {total} batches");
    assert!(!group::submitted().1, "a group flush is still in flight");
}

/// A flush in flight before a core's batch was written does not release it: cores that joined while it was held wait
/// for the next one (held too), and every reply goes out only after that one completes.
#[test_case]
fn group_no_reply_before_a_flush_submitted_after_its_write() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let aps = aps();
    let (a, rest) = (aps[0], &aps[1..]);
    HOLD_UNTIL.store(u64::MAX, Ordering::SeqCst);
    let mut sh = Shared::new();
    let (led0, joins0) = (sum(|s| s.led), sum(|s| s.joins));
    let mut cl = vec![writer(a, 1, "group-order")];
    // Core a writes its batch and leads a flush, held before it is published.
    wait_held(&mut cl, &mut sh, 1);
    let (seq, in_flight) = group::submitted();
    assert!(in_flight);
    let joins_before: Vec<u64> = rest.iter().map(|&c| stats(c).joins).collect();
    for &c in rest {
        cl.push(writer(c, 1, "group-order"));
    }
    drive_until(&mut cl, &mut sh, "the other cores joined", |_| {
        rest.iter().zip(&joins_before).all(|(&c, &j)| stats(c).joins > j)
    });
    drive(&mut cl, &mut sh, 100);
    assert!(cl.iter().all(|c| c.out.is_empty()), "a reply left before any flush completed");
    for &c in &aps {
        let i = info(c);
        assert!(i.appended > i.durable, "core {c} durable while its flush is held: {i:?}");
    }
    // Flush `seq` completes: core a is durable; the others joined after it was submitted, so they wait for `seq + 1`
    // (submitted at once to one of them, and held).
    PERMITS.fetch_add(1, Ordering::SeqCst);
    drive_until(&mut cl, &mut sh, "core a's reply", |cl| replies(&cl[0]) == 1 && HELD.load(Ordering::SeqCst) == 1);
    assert_eq!(cl[0].out, b"+OK\r\n");
    assert_eq!(group::submitted(), (seq + 1, true), "the next flush was not submitted for the waiting cores");
    drive(&mut cl, &mut sh, 100);
    for (i, &c) in rest.iter().enumerate() {
        assert!(cl[i + 1].out.is_empty(), "core {c} replied, released by a flush submitted before its write");
        let w = info(c);
        assert!(w.appended > w.durable, "core {c} durable before its flush completed: {w:?}");
    }
    PERMITS.fetch_add(1, Ordering::SeqCst);
    drive_until(&mut cl, &mut sh, "every reply", |cl| cl.iter().all(|c| replies(c) == 1));
    assert!(cl.iter().all(|c| c.out == b"+OK\r\n"));
    // Two device flushes for every core's batch.
    assert_eq!(sum(|s| s.led) - led0, 2);
    assert_eq!(sum(|s| s.joins) - joins0, aps.len() as u64);
    HOLD_UNTIL.store(0, Ordering::SeqCst);
}

/// A failed group flush fails every core that waited for it (their writes get `-ERR WAL I/O error`, their logs stop),
/// as a failed flush of their own did; the core whose earlier flush succeeded and the other cores keep working.
#[test_case]
fn group_a_failed_flush_fails_every_core_waiting_for_it() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let aps = aps();
    let (a, rest) = (aps[0], &aps[1..]);
    HOLD_UNTIL.store(u64::MAX, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![writer(a, 1, "group-fail")];
    wait_held(&mut cl, &mut sh, 1);
    let joins_before: Vec<u64> = rest.iter().map(|&c| stats(c).joins).collect();
    for &c in rest {
        cl.push(writer(c, 1, "group-fail"));
    }
    drive_until(&mut cl, &mut sh, "the other cores joined", |_| {
        rest.iter().zip(&joins_before).all(|(&c, &j)| stats(c).joins > j)
    });
    PERMITS.fetch_add(1, Ordering::SeqCst);
    drive_until(&mut cl, &mut sh, "core a's reply", |cl| replies(&cl[0]) == 1 && HELD.load(Ordering::SeqCst) == 1);
    assert_eq!(cl[0].out, b"+OK\r\n");
    FAIL_NEXT.store(true, Ordering::SeqCst);
    PERMITS.fetch_add(1, Ordering::SeqCst);
    drive_until(&mut cl, &mut sh, "the failed cores' replies", |cl| cl[1..].iter().all(|c| replies(c) == 1));
    let io = b"-ERR WAL I/O error: not durable\r\n";
    for (i, &c) in rest.iter().enumerate() {
        assert_eq!(cl[i + 1].out, io, "core {c}");
        assert!(info(c).failed, "core {c}'s log did not stop");
        assert_eq!(stats(c).errors, 1, "core {c}");
    }
    assert!(!info(a).failed, "core {a} failed, but its flush had succeeded");
    // Later flushes work on the cores that did not wait for the failed one.
    HOLD_UNTIL.store(0, Ordering::SeqCst);
    let mut more = vec![writer(a, 3, "group-after"), writer(0, 3, "group-after")];
    drive_until(&mut more, &mut sh, "writes after the failure", |cl| cl.iter().all(|c| replies(c) == 3));
    assert!(more.iter().all(|c| c.out == b"+OK\r\n".repeat(3)));
    // Each failed core recovers (as after its own failed flush) and writes again.
    for &c in rest {
        recover(c);
        assert!(!info(c).failed);
    }
    let mut again: Vec<Client> = rest.iter().map(|&c| writer(c, 2, "group-again")).collect();
    drive_until(&mut again, &mut sh, "writes after recovery", |cl| cl.iter().all(|c| replies(c) == 2));
    assert!(again.iter().all(|c| c.out == b"+OK\r\n".repeat(2)));
}

/// A core asked to stop while it leads a held flush: its stop waits for the flush (tasks end only between flushes), the
/// core waiting for the next flush is released, and the group is left idle.
#[test_case]
fn group_a_core_stopping_while_leading_still_releases_the_others() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let aps = aps();
    let (a, b) = (aps[0], aps[1]);
    let hold = Duration::from_millis(300);
    let until = time::now() + hold;
    HOLD_UNTIL.store(until.as_nanos(), Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![writer(a, 1, "group-stop")];
    wait_held(&mut cl, &mut sh, 1);
    let jb = stats(b).joins;
    cl.push(writer(b, 1, "group-stop"));
    drive_until(&mut cl, &mut sh, "core b joined", |_| stats(b).joins > jb);
    assert!(time::now() < until, "the setup outlasted the hold: make it longer");
    // Core a stops now, with its flush held: the stop returns only after the flush completed.
    run_on(a, stop_here, 0).expect("run_on");
    assert!(time::now() >= until, "core a stopped before its flush completed");
    drive_until(&mut cl, &mut sh, "both replies", |cl| cl.iter().all(|c| replies(c) == 1));
    assert!(cl.iter().all(|c| c.out == b"+OK\r\n"), "{:?}", cl.iter().map(|c| c.out.clone()).collect::<Vec<_>>());
    let deadline = time::now() + Duration::from_secs(10);
    while group::submitted().1 {
        assert!(time::now() < deadline, "the group stayed in flight after its leader stopped");
        drive(&mut cl, &mut sh, 10);
    }
    HOLD_UNTIL.store(0, Ordering::SeqCst);
    recover(a);
    let mut again = vec![writer(a, 2, "group-stop-again"), writer(b, 2, "group-stop-again")];
    drive_until(&mut again, &mut sh, "writes after the restart", |cl| cl.iter().all(|c| replies(c) == 2));
    assert!(again.iter().all(|c| c.out == b"+OK\r\n".repeat(2)));
}

// ---------------------------------------------------------------------------------------------------------------------
// Flushes of the tests' own tasks (no log): a leader dropped mid-flush, a BSP task's flush under `block_on`.

/// What a test flush task (`flush_task`) on core `c` ended with: 0 running, 1 `Ok`, 2 an error, 3 dropped.
static RESULT: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
/// Drops core `c`'s test flush (its future) at its next poll.
static DROP: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// A task on core `c` running one `flush_shared`, dropped when `DROP[c]` is set while it is polled (a leader held by
/// `HOLD_UNTIL` is polled on every pass); its outcome in `RESULT[c]`.
fn flush_task(c: usize) -> Pin<Box<dyn Future<Output = ()>>> {
    RESULT[c].store(0, Ordering::SeqCst);
    DROP[c].store(false, Ordering::SeqCst);
    Box::pin(async move {
        let r = {
            let mut f = pin!(storage::flush_shared());
            poll_fn(|cx| {
                if DROP[c].load(Ordering::SeqCst) {
                    return Poll::Ready(None);
                }
                f.as_mut().poll(cx).map(Some)
            })
            .await
        };
        RESULT[c].store(
            match r {
                Some(Ok(())) => 1,
                Some(Err(_)) => 2,
                None => 3,
            },
            Ordering::SeqCst,
        );
    })
}

/// Spins (the BSP runs no `block_on`, the APs run their loops) until `done` holds; panics after 10 s.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = time::now() + Duration::from_secs(10);
    while !done() {
        assert!(time::now() < deadline, "timed out waiting for {what}");
        core::hint::spin_loop();
    }
}

/// A leader whose flush future is dropped before it completed abandons it: the client waiting for that flush is sent
/// back to join (it is not released by the abandoned flush), leads a new one, and is released by it; the dropped
/// leader's core flushes again afterwards (its client slot was freed).
#[test_case]
fn group_a_dropped_leader_sends_its_waiter_back_to_a_later_flush() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let aps = aps();
    assert!(aps.len() >= 3, "needs 4 cores");
    let (a, b, c) = (aps[0], aps[1], aps[2]);
    HOLD_UNTIL.store(u64::MAX, Ordering::SeqCst);
    let (s0, in_flight) = group::submitted();
    assert!(!in_flight);
    spawn_on(a, flush_task, a).expect("spawn_on");
    wait_for("a's held flush", || HELD.load(Ordering::SeqCst) == 1);
    assert_eq!(group::submitted(), (s0 + 1, true));
    let (jb, jc) = (stats(b).joins, stats(c).joins);
    spawn_on(b, flush_task, b).expect("spawn_on");
    spawn_on(c, flush_task, c).expect("spawn_on");
    wait_for("b and c joined", || stats(b).joins > jb && stats(c).joins > jc);
    let (lb, lc) = (stats(b).led, stats(c).led);
    // Flush s0 + 1 completes: a is released, s0 + 2 goes to b or c (held), the other waits for it.
    PERMITS.fetch_add(1, Ordering::SeqCst);
    wait_for("a's result and the next leader", || {
        RESULT[a].load(Ordering::SeqCst) == 1
            && HELD.load(Ordering::SeqCst) == 1
            && stats(b).led + stats(c).led == lb + lc + 1
    });
    assert_eq!(group::submitted(), (s0 + 2, true));
    let (leader, other) = if stats(b).led > lb { (b, c) } else { (c, b) };
    let led_other = stats(other).led;
    let carried_other = stats(other).carried;
    // The new leader's flush future is dropped: it abandons s0 + 2.
    DROP[leader].store(true, Ordering::SeqCst);
    wait_for("the leader dropped", || RESULT[leader].load(Ordering::SeqCst) == 3);
    // The other joins again: the group was idle, so it leads s0 + 3 itself (held). The hook's count of held leaders
    // keeps the dropped one (dropped inside the hold, before its decrement): 2, then taken back to 1, or every later
    // test's `wait_held` would be off by one.
    wait_for("the waiter's new flush", || group::submitted() == (s0 + 3, true) && HELD.load(Ordering::SeqCst) == 2);
    HELD.fetch_sub(1, Ordering::SeqCst);
    assert_eq!(RESULT[other].load(Ordering::SeqCst), 0, "core {other} was released by the abandoned flush");
    PERMITS.fetch_add(1, Ordering::SeqCst);
    wait_for("the waiter's result", || RESULT[other].load(Ordering::SeqCst) != 0);
    assert_eq!(RESULT[other].load(Ordering::SeqCst), 1, "core {other}'s flush after the abandon failed");
    assert_eq!(group::submitted(), (s0 + 3, false));
    assert_eq!(stats(other).led, led_other + 1, "core {other} did not lead the flush after the abandon");
    assert_eq!(stats(other).carried, carried_other, "core {other} counted as released by another's flush");
    // The dropped leader's core flushes again.
    HOLD_UNTIL.store(0, Ordering::SeqCst);
    spawn_on(leader, flush_task, leader).expect("spawn_on");
    wait_for("the dropped leader's next flush", || RESULT[leader].load(Ordering::SeqCst) != 0);
    assert_eq!(RESULT[leader].load(Ordering::SeqCst), 1);
    assert_eq!(group::submitted(), (s0 + 4, false));
}

/// A BSP task that joined a flush (waiting for an AP's held one, then named the next leader): the BSP's `block_on`
/// whose own future completed meanwhile does not return before that flush completed (`reactor::LoopHold`), else the
/// BSP's task, the next flush's leader, would not run until the BSP's next `block_on`.
#[test_case]
fn group_block_on_does_not_return_while_a_bsp_task_has_a_joined_flush() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let a = aps()[0];
    let until = time::now() + Duration::from_millis(300);
    HOLD_UNTIL.store(until.as_nanos(), Ordering::SeqCst);
    let (s0, _) = group::submitted();
    spawn_on(a, flush_task, a).expect("spawn_on");
    wait_for("a's held flush", || HELD.load(Ordering::SeqCst) == 1);
    let before = group::stats();
    reactor::spawn(flush_task(0)).map_err(|_| "spawn").expect("spawn on the BSP");
    // Returns once the BSP's task joined (it waits for s0 + 2): its flush is still open.
    block_on(poll_fn(|cx| {
        if group::stats().joins > before.joins {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }));
    assert!(time::now() >= until, "block_on returned while its core's task waited for a flush");
    assert_eq!(RESULT[0].load(Ordering::SeqCst), 1, "the BSP task's flush did not complete inside block_on");
    let after = group::stats();
    assert_eq!(after.led, before.led + 1, "the BSP task did not lead the flush handed on to it");
    assert_eq!(group::submitted(), (s0 + 2, false));
    wait_for("a's result", || RESULT[a].load(Ordering::SeqCst) == 1);
}

/// A `block_on(flush_shared())` (the superblock and table-removal paths) joined while an AP's flush is in flight: it
/// waits for the next one (named its leader), not the one in flight, and returns `Ok` after both.
#[test_case]
fn group_block_on_flush_shared_waits_for_a_flush_submitted_after_it_joined() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let a = aps()[0];
    let until = time::now() + Duration::from_millis(300);
    HOLD_UNTIL.store(until.as_nanos(), Ordering::SeqCst);
    let (s0, _) = group::submitted();
    spawn_on(a, flush_task, a).expect("spawn_on");
    wait_for("a's held flush", || HELD.load(Ordering::SeqCst) == 1);
    let before = group::stats();
    assert_eq!(block_on(storage::flush_shared()), Ok(()));
    assert!(time::now() >= until, "released by the flush in flight when it joined");
    assert_eq!(group::submitted(), (s0 + 2, false));
    let after = group::stats();
    assert_eq!((after.joins, after.led, after.carried), (before.joins + 1, before.led + 1, before.carried));
    wait_for("a's result", || RESULT[a].load(Ordering::SeqCst) == 1);
}

/// A waiter whose core is asked to stop while the flush it waits for is not yet submitted: the stop waits until the
/// waiter, named the next flush's leader, led and completed it; its reply goes out and the group ends idle.
#[test_case]
fn group_a_waiting_core_that_stops_still_leads_the_flush_handed_to_it() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let aps = aps();
    let (a, b) = (aps[0], aps[1]);
    let until = time::now() + Duration::from_millis(300);
    HOLD_UNTIL.store(until.as_nanos(), Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![writer(a, 1, "group-wstop")];
    wait_held(&mut cl, &mut sh, 1);
    let (s0, _) = group::submitted();
    let jb = stats(b).joins;
    let lb = stats(b).led;
    cl.push(writer(b, 1, "group-wstop"));
    drive_until(&mut cl, &mut sh, "core b joined", |_| stats(b).joins > jb);
    assert!(time::now() < until, "the setup outlasted the hold: make it longer");
    run_on(b, stop_here, 0).expect("run_on");
    assert!(time::now() >= until, "core b stopped before the flush it waited for completed");
    assert_eq!(stats(b).led, lb + 1, "core b was not named the next leader");
    assert_eq!(group::submitted(), (s0 + 1, false), "the group was left in flight");
    drive_until(&mut cl, &mut sh, "both replies", |cl| cl.iter().all(|c| replies(c) == 1));
    assert!(cl.iter().all(|c| c.out == b"+OK\r\n"));
    HOLD_UNTIL.store(0, Ordering::SeqCst);
    recover(b);
    let mut again = vec![writer(b, 2, "group-wstop-again")];
    drive_until(&mut again, &mut sh, "writes after the restart", |cl| cl.iter().all(|c| replies(c) == 2));
    assert!(again.iter().all(|c| c.out == b"+OK\r\n".repeat(2)));
}

/// A completion that finds no waiter to hand the next flush to (`Next::Me`; here a scan limited by `SCAN_ONCE`) makes
/// the completer lead it itself: its own result comes only after that flush, which releases the waiter.
#[test_case]
fn group_a_completer_with_no_waiter_to_name_leads_the_next_flush_itself() {
    let _s = Session::start();
    if !storage::volatile_cache() {
        return;
    }
    let aps = aps();
    let (a, b) = (aps[0], aps[1]);
    HOLD_UNTIL.store(u64::MAX, Ordering::SeqCst);
    let (s0, _) = group::submitted();
    spawn_on(a, flush_task, a).expect("spawn_on");
    wait_for("a's held flush", || HELD.load(Ordering::SeqCst) == 1);
    let jb = stats(b).joins;
    spawn_on(b, flush_task, b).expect("spawn_on");
    wait_for("b joined", || stats(b).joins > jb);
    let (la, lb, cb) = (stats(a).led, stats(b).led, stats(b).carried);
    // Only the BSP's clients are scanned: b (waiting for s0 + 2) is not found, so a leads s0 + 2 too (held).
    SCAN_ONCE.store(group::CLIENTS_PER_CORE, Ordering::SeqCst);
    PERMITS.fetch_add(1, Ordering::SeqCst);
    wait_for("a's second flush", || stats(a).led == la + 1 && HELD.load(Ordering::SeqCst) == 1);
    assert_eq!(group::submitted(), (s0 + 2, true));
    assert_eq!(RESULT[a].load(Ordering::SeqCst), 0, "a returned before the flush it leads again");
    assert_eq!(RESULT[b].load(Ordering::SeqCst), 0, "b released by the flush submitted before its join");
    PERMITS.fetch_add(1, Ordering::SeqCst);
    wait_for("both results", || RESULT[a].load(Ordering::SeqCst) == 1 && RESULT[b].load(Ordering::SeqCst) == 1);
    assert_eq!(group::submitted(), (s0 + 2, false));
    assert_eq!((stats(b).led, stats(b).carried), (lb, cb + 1), "b was not released by a's second flush");
}
