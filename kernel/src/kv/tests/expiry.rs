//! Commands judge key expiry by their core's cached time (roadmap 8.2b-i, ADR 0013 "One clock per core"): a key
//! given an expiry a little ahead reads as present in the stretch that set it and as absent once the owner's cached
//! time has reached the expiry, exactly then. No command sets an expiry before roadmap 8.3, so the test writes the
//! key through the store, on its owner; the reads go through the commands (`execute` on the owner, then a
//! connection).
//!
//! The second half (roadmap 8.2b-ii, "Table values") is about values that live only in tables: their expiry comes
//! with them through every read path of the kernel (point reads from the disk and from the block cache, MGET's
//! reads, the bits of multi-key jobs, scans) and is judged when the command runs. Those tests put the values into
//! tables through the store and a flush, and move the wall clock past an expiry with the test hook
//! (`time::wall::advance_for_test`) instead of waiting for it, so no flush has to win a race against a real TTL.

use alloc::{boxed::Box, format, vec, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

use kvstore::{
    exec::{self, Known, TableState},
    logged::NoLog,
    mem::MAX_FROZEN,
};

use super::{
    MemPipe, YieldNow, bulk, cmd, ends_with_n_replies,
    holds::{IO, NIL, OK, del, fail_log, int, jobs_on, one_reply, until, wait_quiet},
    keys_of,
    lsm::{SMALL, flush_all, freeze_at_all, hold_compactions, kick_flusher_here, lsm_info, set_cache_on, value},
    mget::{Cap, GATHER_OOM, Line, array, expect, mget, no_charge, passes},
    mset::msetnx,
    serve, setup,
    wal::{Client, Session, drive, info, jobs_stats, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    kv::{
        Args, Fail, Op, Outcome, Ran, execute,
        gather::{self, PACE_HELD, PACE_HOLD},
        hasher,
        jobs::{self, SeqKeys, Target, hold_ran, reserve_hold},
        lsm,
        server::{Conn, Shared},
        wal, with_store,
    },
    mesh::Message,
    reactor, run_on,
    time::{self, Duration},
};

struct Probe<'a> {
    key: &'a [u8],
    hash: u64,
    /// How far ahead of the owner's cached time the expiry is set, in ms.
    ttl_ms: u64,
}

impl Probe<'_> {
    fn arg(&self) -> usize {
        self as *const Probe<'_> as usize
    }
}

/// GET of the probe's key through the command path, on its owner: whether it is there.
fn get_here(p: &Probe<'_>) -> bool {
    match execute(Op::Get, Args::Key { hash: p.hash, key: p.key, value: &[], n: 0 }) {
        Ran::Done(Outcome::Small { .. }) => true,
        Ran::Done(Outcome::Nil) => false,
        _ => panic!("kv: GET of the probe key was neither a small value nor nil"),
    }
}

/// On the key's owner: SET with an expiry `ttl_ms` after the cached time, then a GET in the same synchronous stretch,
/// which must find it. Returns the expiry.
fn set_with_expiry_here(arg: usize) -> u64 {
    // SAFETY: `arg` is the caller's `Probe`, alive until `run_on` returns.
    let p = unsafe { &*(arg as *const Probe<'_>) };
    let now = reactor::now_ms();
    let expiry = now + p.ttl_ms;
    let set = with_store(|m| {
        let args = exec::Args::Key { hash: p.hash, key: p.key, value: b"v", n: 0, expiry };
        matches!(
            exec::execute::<NoLog>(m, None, Op::Set, args, &exec::NoTables, now, &mut Vec::new()),
            exec::Exec::Done(exec::Outcome::Ok)
        )
    });
    assert_eq!(set, Some(true), "kv: the SET with an expiry failed");
    assert!(get_here(p), "kv: a key whose expiry is {} ms ahead is absent in the stretch that set it", p.ttl_ms);
    assert_eq!(reactor::now_ms(), now, "kv: the cached time changed within a call body");
    expiry
}

/// On the key's owner: a GET and the cached time it was judged at (one synchronous stretch), as
/// `cached time << 1 | present`.
fn judged_here(arg: usize) -> u64 {
    // SAFETY: as in `set_with_expiry_here`.
    let p = unsafe { &*(arg as *const Probe<'_>) };
    let present = get_here(p);
    (reactor::now_ms() << 1) | u64::from(present)
}

#[test_case]
fn commands_judge_expiry_by_now_ms_of_the_owner_core() {
    let (mut conn, mut sh) = setup();
    assert!(!wal::on(), "this test writes past the log: it needs the log off");
    let cores = cpu_count();
    let mut owners = vec![1, cores - 1];
    owners.dedup();
    let mut seen_present = 0;
    for owner in owners {
        let key = keys_of(owner, 1, "now_ms-expiry").remove(0);
        let lasting = keys_of(owner, 1, "now_ms-lasting").remove(0);
        let p = Probe { key: &key, hash: hasher().hash(&key), ttl_ms: 30 };
        let expiry = run_on(owner, set_with_expiry_here, p.arg()).expect("run_on");
        // One hour ahead: there for the whole test.
        let long = Probe { key: &lasting, hash: hasher().hash(&lasting), ttl_ms: 3_600_000 };
        run_on(owner, set_with_expiry_here, long.arg()).expect("run_on");

        // The owner's answer is exactly "its cached time has not reached the expiry", until it has.
        let deadline = time::now() + Duration::from_secs(20);
        loop {
            let r = run_on(owner, judged_here, p.arg()).expect("run_on");
            let (present, at) = (r & 1 == 1, r >> 1);
            assert_eq!(
                present,
                at < expiry,
                "core {owner} judged the key at its cached time {at}, the expiry is {expiry}: present = {present}"
            );
            if !present {
                break;
            }
            seen_present += 1;
            assert!(time::now() < deadline, "the key did not expire within 20 s of an expiry 30 ms ahead");
            time::busy_wait(Duration::from_millis(1));
        }

        // Through a connection: the single-key commands and MGET (its own read of the time) agree, and the key with
        // the far expiry is still there.
        let mut input = Vec::new();
        input.extend(cmd(&[b"GET", &key]));
        input.extend(cmd(&[b"EXISTS", &key]));
        input.extend(cmd(&[b"MGET", &key, &lasting]));
        input.extend(cmd(&[b"GET", &lasting]));
        // A write to the expired key starts from nothing (APPEND makes a new value), and a plain SET has no expiry.
        input.extend(cmd(&[b"APPEND", &key, b"new"]));
        input.extend(cmd(&[b"GET", &key]));
        input.extend(cmd(&[b"DEL", &key, &lasting]));
        let want = b"$-1\r\n:0\r\n*2\r\n$-1\r\n$1\r\nv\r\n$1\r\nv\r\n:3\r\n$3\r\nnew\r\n:2\r\n";
        let mut pipe = MemPipe::new(4096, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &input, ends_with_n_replies(12));
        assert_eq!(
            alloc::string::String::from_utf8_lossy(&out),
            alloc::string::String::from_utf8_lossy(want),
            "core {owner}"
        );
    }
    info!("    the key was seen present {seen_present} times before its expiry");
}

/// Runs `judged_here` on the owner until the key reads as absent there (20 s at most), checking on the way that the
/// owner's answer is exactly "its cached time has not reached the expiry".
fn wait_until_expired(owner: usize, p: &Probe<'_>, expiry: u64) {
    let deadline = time::now() + Duration::from_secs(20);
    loop {
        let r = run_on(owner, judged_here, p.arg()).expect("run_on");
        let (present, at) = (r & 1 == 1, r >> 1);
        assert_eq!(present, at < expiry, "core {owner} judged the key at {at}, the expiry is {expiry}");
        if !present {
            return;
        }
        assert!(time::now() < deadline, "the key did not expire within 20 s of an expiry {} ms ahead", p.ttl_ms);
        time::busy_wait(Duration::from_millis(1));
    }
}

/// `KEYS pattern` through a connection: its keys, sorted.
fn keys_matching(pattern: &[u8]) -> Vec<Vec<u8>> {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let done = |o: &[u8]| o.starts_with(b"-") && o.ends_with(b"\r\n") || super::lsm::parse_array(o).is_some();
    let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"KEYS", pattern]), done);
    let mut keys = super::lsm::parse_array(&out)
        .unwrap_or_else(|| panic!("KEYS: not an array: {:?}", alloc::string::String::from_utf8_lossy(&out)));
    keys.sort();
    keys
}

/// KEYS leaves out a key that has expired by its owner's cached time (ADR 0013: "KEYS and scans of tables skip
/// them"), here on the path without a log, where KEYS lists the active store alone (`list_keys`). A key whose expiry
/// is still ahead is listed.
#[test_case]
fn keys_leaves_out_a_key_expired_by_the_owners_cached_time() {
    let (mut conn, mut sh) = setup();
    assert!(!wal::on(), "this test writes past the log: it needs the log off");
    let owner = cpu_count() - 1;
    let key = keys_of(owner, 1, "now_ms-keys-short").remove(0);
    let lasting = keys_of(owner, 1, "now_ms-keys-lasting").remove(0);
    let plain = keys_of(owner, 1, "now_ms-keys-plain").remove(0);
    let p = Probe { key: &key, hash: hasher().hash(&key), ttl_ms: 30 };
    let long = Probe { key: &lasting, hash: hasher().hash(&lasting), ttl_ms: 3_600_000 };
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", &plain, b"v"]), ends_with_n_replies(1));
    assert_eq!(out, b"+OK\r\n");
    run_on(owner, set_with_expiry_here, long.arg()).expect("run_on");
    let expiry = run_on(owner, set_with_expiry_here, p.arg()).expect("run_on");
    wait_until_expired(owner, &p, expiry);

    let mut want = vec![lasting.clone(), plain.clone()];
    want.sort();
    let listed = keys_matching(b"now_ms-keys-*");
    // Cleanup first, so a failure leaves no keys behind for the tests that count them.
    let mut pipe = MemPipe::new(4096, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"DEL", &key, &lasting, &plain]), ends_with_n_replies(1));
    let names = |keys: &[Vec<u8>]| -> Vec<alloc::string::String> {
        keys.iter().map(|k| alloc::string::String::from_utf8_lossy(k).into_owned()).collect()
    };
    assert_eq!(names(&listed), names(&want), "KEYS listed a key that expired (or left out one that has not)");
}

/// On the key's owner, with the log on: SET with an expiry `ttl_ms` after the cached time, as `kv::run` does a write
/// (room in the store and the log, then the command with its `SetEx` record), then a GET in the same synchronous
/// stretch. Returns the expiry.
fn set_with_expiry_logged_here(arg: usize) -> u64 {
    use kvstore::redo::{EXPIRY_BYTES, KEY_RECORD_OVERHEAD};
    // SAFETY: `arg` is the caller's `Probe`, alive until `run_on` returns.
    let p = unsafe { &*(arg as *const Probe<'_>) };
    let now = reactor::now_ms();
    let expiry = now + p.ttl_ms;
    let bound = KEY_RECORD_OVERHEAD + EXPIRY_BYTES + p.key.len() + 1;
    let grow = kvstore::entry_cost(p.key.len(), 1 + kvstore::value::HEADER);
    assert!(matches!(lsm::admit(grow, bound, lsm::WriteKind::Adds), Ok(())), "kv: no room for the SET");
    assert!(matches!(wal::reserve(bound), Ok(())), "kv: no room in the log for the SET");
    let set = with_store(|m| {
        wal::with_log(|log, scratch| {
            let args = exec::Args::Key { hash: p.hash, key: p.key, value: b"v", n: 0, expiry };
            matches!(
                exec::execute(m, Some(log), Op::Set, args, &exec::NoTables, now, scratch),
                exec::Exec::Done(exec::Outcome::Ok)
            )
        })
    })
    .flatten();
    assert_eq!(set, Some(true), "kv: the logged SET with an expiry failed");
    assert!(get_here(p), "kv: a key whose expiry is {} ms ahead is absent in the stretch that set it", p.ttl_ms);
    expiry
}

/// The merge scan (KEYS once a frozen store or a table lies below the active one: `lsm::begin_scan`) judges the
/// memtables' values by the owner's cached time too: with the log on and the owner's frozen store held back from its
/// flush, an expired key is left out, one with a later expiry and one without are listed.
#[test_case]
fn scan_of_memtables_leaves_out_a_key_expired_by_the_owners_cached_time() {
    use core::sync::atomic::Ordering;

    use super::lsm::{freeze_now_here, kick_flusher_here, lsm_info};
    let _s = super::wal::Session::start();
    assert!(wal::on());
    let (mut conn, mut sh) = setup();
    let owner = cpu_count() - 1;
    let key = keys_of(owner, 1, "now_ms-scan-short").remove(0);
    let lasting = keys_of(owner, 1, "now_ms-scan-lasting").remove(0);
    let plain = keys_of(owner, 1, "now_ms-scan-plain").remove(0);
    let p = Probe { key: &key, hash: hasher().hash(&key), ttl_ms: 60 };
    let long = Probe { key: &lasting, hash: hasher().hash(&lasting), ttl_ms: 3_600_000 };
    run_on(owner, set_with_expiry_logged_here, long.arg()).expect("run_on");
    let expiry = run_on(owner, set_with_expiry_logged_here, p.arg()).expect("run_on");
    // A plain SET through a connection: its reply waits for the log, so the two records before it are durable too.
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", &plain, b"v"]), ends_with_n_replies(1));
    assert_eq!(out, b"+OK\r\n");
    // The three keys go into a frozen store that stays in memory: KEYS now needs the merge scan.
    lsm::FLUSH_HOLD[owner].store(true, Ordering::SeqCst);
    assert_eq!(run_on(owner, freeze_now_here, 0).expect("run_on"), 1, "CPU {owner} had nothing to freeze");
    let scans = lsm_info(owner).stats.scans;
    let names = |keys: &[Vec<u8>]| -> Vec<alloc::string::String> {
        keys.iter().map(|k| alloc::string::String::from_utf8_lossy(k).into_owned()).collect()
    };
    let mut all = vec![key.clone(), lasting.clone(), plain.clone()];
    all.sort();
    let mut live = vec![lasting.clone(), plain.clone()];
    live.sort();
    // Before the expiry (if this core got here within the 60 ms: otherwise only the second half is checked).
    let early = keys_matching(b"now_ms-scan-*");
    let r = run_on(owner, judged_here, p.arg()).expect("run_on");
    if r & 1 == 1 {
        assert_eq!(names(&early), names(&all), "KEYS left out a key whose expiry is still ahead");
    } else {
        info!("    the key had expired before the first KEYS returned: only the scan after the expiry is checked");
    }
    wait_until_expired(owner, &p, expiry);
    let listed = keys_matching(b"now_ms-scan-*");
    let i = lsm_info(owner);
    assert!(i.frozen >= 1, "CPU {owner}'s frozen store was flushed: the scan did not read it from memory: {i:?}");
    assert!(i.stats.scans >= scans + 2, "KEYS did not go through the merge scan on CPU {owner}: {i:?}");
    assert_eq!(names(&listed), names(&live), "the merge scan listed an expired key (or left out a live one)");
    lsm::FLUSH_HOLD[owner].store(false, Ordering::SeqCst);
    run_on(owner, kick_flusher_here, 0).expect("run_on");
}

/// Runs `f(arg)` on `owner` as a command of that core runs: in a `run_on` body on an AP (its pass refreshed the
/// cached time before the call), inside `block_on` on the boot CPU (refreshed before the future's poll).
fn on_owner(owner: usize, f: fn(usize) -> u64, arg: usize) -> u64 {
    if owner == 0 { reactor::block_on(async { f(arg) }) } else { run_on(owner, f, arg).expect("run_on") }
}

/// The same judgment with the log on, which is how the server runs: `kv::run` then takes its other branch (room in
/// the log, the store and the log together) and hands the core's cached time to it. A key of an AP and one of the
/// boot CPU, whose commands run inside `block_on`: present until the owner's cached time reaches the expiry, absent
/// from then on, through `execute` and through a connection.
#[test_case]
fn commands_judge_expiry_by_now_ms_of_the_owner_core_with_the_log_on() {
    let _s = super::wal::Session::start();
    assert!(wal::on());
    let (mut conn, mut sh) = setup();
    let mut seen_present = 0;
    for owner in [0, cpu_count() - 1] {
        let key = keys_of(owner, 1, "now_ms-logged").remove(0);
        let lasting = keys_of(owner, 1, "now_ms-logged-lasting").remove(0);
        let p = Probe { key: &key, hash: hasher().hash(&key), ttl_ms: 40 };
        let long = Probe { key: &lasting, hash: hasher().hash(&lasting), ttl_ms: 3_600_000 };
        on_owner(owner, set_with_expiry_logged_here, long.arg());
        let expiry = on_owner(owner, set_with_expiry_logged_here, p.arg());
        let deadline = time::now() + Duration::from_secs(20);
        loop {
            let r = on_owner(owner, judged_here, p.arg());
            let (present, at) = (r & 1 == 1, r >> 1);
            assert_eq!(present, at < expiry, "core {owner} judged the key at {at}, the expiry is {expiry} (log on)");
            if !present {
                break;
            }
            seen_present += 1;
            assert!(time::now() < deadline, "the key did not expire within 20 s of an expiry 40 ms ahead");
            time::busy_wait(Duration::from_millis(1));
        }
        // Through a connection, as a client sees it. The writes' replies wait for their log records.
        let mut input = Vec::new();
        input.extend(cmd(&[b"GET", &key]));
        input.extend(cmd(&[b"EXISTS", &key]));
        input.extend(cmd(&[b"MGET", &key, &lasting]));
        input.extend(cmd(&[b"APPEND", &key, b"new"]));
        input.extend(cmd(&[b"GET", &key]));
        input.extend(cmd(&[b"DEL", &key, &lasting]));
        let want = b"$-1\r\n:0\r\n*2\r\n$-1\r\n$1\r\nv\r\n:3\r\n$3\r\nnew\r\n:2\r\n";
        let mut pipe = MemPipe::new(4096, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &input, ends_with_n_replies(10));
        assert_eq!(
            alloc::string::String::from_utf8_lossy(&out),
            alloc::string::String::from_utf8_lossy(want),
            "core {owner}"
        );
    }
    assert!(seen_present >= 2, "neither key was ever seen before its expiry: the test checked only the absent side");
    info!("    with the log on the keys were seen present {seen_present} times before their expiry");
}

/// A key the boot CPU owns, set and judged inside one `block_on`: the boot CPU's cached time moves only there (before
/// the future's polls and in the passes between them), so the key must be set by the refreshed time, not the stale
/// one from before the call, and must expire while the future sleeps and polls.
#[test_case]
fn a_key_of_the_boot_cpu_is_judged_by_the_time_its_block_on_keeps_fresh() {
    let (mut conn, mut sh) = setup();
    assert!(!wal::on(), "this test writes past the log: it needs the log off");
    let key = keys_of(0, 1, "now_ms-bsp").remove(0);
    let p = Probe { key: &key, hash: hasher().hash(&key), ttl_ms: 30 };
    // Outside `block_on` nothing refreshes the boot CPU's cached time: after 50 ms it is at least that stale.
    let stale = reactor::now_ms();
    time::busy_wait(Duration::from_millis(50));
    assert_eq!(reactor::now_ms(), stale, "the boot CPU's cached time moved outside block_on");
    let (expiry, seen_present, polls) = reactor::block_on(async {
        // The first poll: the cached time is fresh, so an expiry 30 ms after it is still ahead of the clock.
        let set_at = reactor::now_ms();
        assert!(set_at >= stale + 50, "block_on polled its future with a cached time {} ms old", stale + 50 - set_at);
        let expiry = set_with_expiry_here(p.arg());
        assert_eq!(expiry, set_at + p.ttl_ms);
        let deadline = time::now() + Duration::from_secs(20);
        let (mut seen_present, mut polls) = (0, 0);
        loop {
            // One synchronous stretch: the GET and the time it was judged at.
            let (present, at) = (get_here(&p), reactor::now_ms());
            assert_eq!(present, at < expiry, "the boot CPU judged its key at {at}, the expiry is {expiry}");
            polls += 1;
            if !present {
                break (expiry, seen_present, polls);
            }
            seen_present += 1;
            assert!(time::now() < deadline, "the key did not expire within 20 s of an expiry 30 ms ahead");
            reactor::sleep(Duration::from_millis(2)).await;
        }
    });
    assert!(seen_present >= 1, "the key was never seen before its expiry: only the absent side was checked");
    // After `block_on` the cached time stays where its last pass left it: at or past the expiry.
    assert!(reactor::now_ms() >= expiry);
    // Through a connection (`serve` runs the boot CPU's loop): gone, and a write starts from nothing.
    let mut input = Vec::new();
    input.extend(cmd(&[b"GET", &key]));
    input.extend(cmd(&[b"EXISTS", &key]));
    input.extend(cmd(&[b"APPEND", &key, b"new"]));
    input.extend(cmd(&[b"DEL", &key]));
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &input, ends_with_n_replies(4));
    assert_eq!(alloc::string::String::from_utf8_lossy(&out), "$-1\r\n:0\r\n:3\r\n:1\r\n");
    info!("    the boot CPU saw its key present {seen_present} times in {polls} polls of one block_on");
}

// ---------------------------------------------------------------------------------------------------------------------
// Table values (roadmap 8.2b-ii)

const HOUR: u64 = 3_600_000;

/// A SET with an absolute expiry, for [`put_timed_here`].
struct Timed<'a> {
    key: &'a [u8],
    value: &'a [u8],
    expiry: u64,
}

/// On the key's owner, with the log on: SET with the expiry, as `kv::run` does a write (room in the store and the
/// log, then the command with its `SetEx` record).
fn put_timed_here(arg: usize) -> u64 {
    use kvstore::redo::{EXPIRY_BYTES, KEY_RECORD_OVERHEAD};
    // SAFETY: `arg` is the caller's `Timed`, alive until the call returns.
    let t = unsafe { &*(arg as *const Timed<'_>) };
    let now = reactor::now_ms();
    assert!(now < t.expiry, "kv: the test's expiry {} is not ahead of the cached time {now}", t.expiry);
    let hash = hasher().hash(t.key);
    let bound = KEY_RECORD_OVERHEAD + EXPIRY_BYTES + t.key.len() + t.value.len();
    let grow = kvstore::entry_cost(t.key.len(), t.value.len() + kvstore::value::HEADER);
    assert!(matches!(lsm::admit(grow, bound, lsm::WriteKind::Adds), Ok(())), "kv: no room for the SET");
    assert!(matches!(wal::reserve(bound), Ok(())), "kv: no room in the log for the SET");
    let set = with_store(|m| {
        wal::with_log(|log, scratch| {
            let args = exec::Args::Key { hash, key: t.key, value: t.value, n: 0, expiry: t.expiry };
            matches!(
                exec::execute(m, Some(log), Op::Set, args, &exec::NoTables, now, scratch),
                exec::Exec::Done(exec::Outcome::Ok)
            )
        })
    })
    .flatten();
    assert_eq!(set, Some(true), "kv: the logged SET with an expiry failed");
    1
}

fn owner_of(key: &[u8]) -> usize {
    shard::owner(hasher().hash(key), cpu_count())
}

/// Writes every `(key, value, expiry)` on its owner. Not durable yet: a command through a connection to each owner
/// after it (its reply waits for the log) makes it so.
fn put_timed(items: &[(&[u8], &[u8], u64)]) {
    for &(key, value, expiry) in items {
        let t = Timed { key, value, expiry };
        assert_eq!(on_owner(owner_of(key), put_timed_here, &t as *const Timed<'_> as usize), 1);
    }
}

fn refresh_here(_: usize) -> u64 {
    reactor::refresh_now()
}

/// Moves the wall clock to `at` (Unix ms) or past it, for good, and every core's cached time with it.
fn advance_to(at: u64) {
    let now = time::wall::wall_ms();
    if now < at {
        time::wall::advance_for_test(at - now);
    }
    for c in 0..cpu_count() {
        let seen = if c == get_cpu_id() { reactor::refresh_now() } else { run_on(c, refresh_here, 0).expect("run_on") };
        assert!(seen >= at, "core {c}'s cached time {seen} did not follow the clock to {at}");
    }
}

fn in_memory_here(_: usize) -> u64 {
    with_store(|m| m.active().entries() + m.frozen().len()).unwrap_or(0) as u64
}

/// Freezes and flushes every core's store; every core in `owners` then has tables and nothing in memory.
fn flush_to_tables(owners: &[usize]) {
    flush_all();
    for &o in owners {
        let i = lsm_info(o);
        assert!(i.tables >= 1 && i.frozen == 0, "core {o}: {i:?}");
        assert_eq!(run_on(o, in_memory_here, 0), Ok(0), "core {o}: a key is still in memory");
    }
}

/// `name key...`.
fn multi(name: &[u8], keys: &[&Vec<u8>]) -> Vec<u8> {
    let mut args: Vec<&[u8]> = vec![name];
    args.extend(keys.iter().map(|k| k.as_slice()));
    cmd(&args)
}

/// Commands and the replies they must get, sent pipelined on one connection.
#[derive(Default)]
struct Script {
    input: Vec<u8>,
    want: Vec<u8>,
}

impl Script {
    fn add(&mut self, args: &[&[u8]], reply: &[u8]) -> &mut Script {
        self.input.extend(cmd(args));
        self.want.extend_from_slice(reply);
        self
    }

    fn many(&mut self, name: &[u8], keys: &[&Vec<u8>], reply: &[u8]) -> &mut Script {
        self.input.extend(multi(name, keys));
        self.want.extend_from_slice(reply);
        self
    }

    fn run(&self, what: &str) {
        expect(&self.input, &self.want, what);
    }
}

fn names(keys: &[Vec<u8>]) -> Vec<alloc::string::String> {
    keys.iter().map(|k| alloc::string::String::from_utf8_lossy(k).into_owned()).collect()
}

/// The keys of one owner in `expiry_of_a_table_value_is_judged_by_every_command`.
struct Keys {
    /// With the early expiry: read only; written before the expiry; written after it through the block cache;
    /// written after it without a cache; used by the commands over both owners.
    r: Vec<Vec<u8>>,
    b: Vec<Vec<u8>>,
    c: Vec<Vec<u8>>,
    d: Vec<Vec<u8>>,
    x: Vec<Vec<u8>>,
    /// With an expiry far ahead.
    l: Vec<Vec<u8>>,
    /// Without one.
    p: Vec<u8>,
    /// Never written.
    missing: Vec<u8>,
    fresh: Vec<u8>,
}

impl Keys {
    fn of(o: usize) -> Keys {
        let k = |group: &str, n: usize| keys_of(o, n, &format!("exp-cmd-{group}"));
        Keys {
            r: k("r", 2),
            b: k("b", 8),
            c: k("c", 10),
            d: k("d", 10),
            x: k("x", 3),
            l: k("l", 5),
            p: k("p", 1).remove(0),
            missing: k("missing", 1).remove(0),
            fresh: k("fresh", 1).remove(0),
        }
    }

    /// The keys with the early expiry.
    fn timed(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.r.iter().chain(&self.b).chain(&self.c).chain(&self.d).chain(&self.x)
    }

    /// What a key is set to: the counters (index 2 of the groups that are written) to 10, the others to their name.
    fn val(&self, key: &[u8]) -> Vec<u8> {
        if [&self.b[2], &self.c[2], &self.d[2]].iter().any(|k| k.as_slice() == key) {
            b"10".to_vec()
        } else {
            [&b"v-"[..], key].concat()
        }
    }
}

/// The commands on keys that expired in the tables (`g`: a group of ten no command has touched): each sees no key,
/// and a write starts from nothing. `Keys::r` and `l[0]` are only read; `l[extra]` is deleted.
fn after_the_expiry(k: &Keys, g: &[Vec<u8>], extra: usize) -> Script {
    let (r, l) = (&k.r, &k.l);
    let mut s = Script::default();
    s.add(&[b"GET", &r[0]], NIL).add(&[b"EXISTS", &r[0]], &int(0)).add(&[b"STRLEN", &r[0]], &int(0));
    let lasting = k.val(&l[0]);
    s.many(
        b"MGET",
        &[&r[0], &l[0], &k.p, &k.missing, &r[1]],
        &array([None, Some(&lasting[..]), Some(&b"plain"[..]), None, None]),
    );
    s.many(b"EXISTS", &[&r[0], &r[1], &l[0], &k.missing], &int(1));
    s.add(&[b"DEL", &g[0]], &int(0));
    s.add(&[b"APPEND", &g[1], b"+x"], &int(2)).add(&[b"GET", &g[1]], &bulk(b"+x"));
    s.add(&[b"INCR", &g[2]], &int(1));
    s.add(&[b"GETSET", &g[3], b"new"], NIL);
    s.add(&[b"SET", &g[4], b"yes", b"NX"], OK).add(&[b"GET", &g[4]], &bulk(b"yes"));
    s.add(&[b"SET", &g[5], b"no", b"XX"], NIL).add(&[b"GET", &g[5]], NIL);
    s.many(b"DEL", &[&g[6], &g[7], &l[extra], &k.missing], &int(1));
    s.input.extend(msetnx(&g[8..10], b"nx"));
    s.want.extend(int(1));
    s.add(&[b"GET", &g[8]], &bulk(b"nx")).add(&[b"GET", &g[9]], &bulk(b"nx"));
    s
}

/// Every command over keys that live only in tables, of this core and of another: before their expiry the values are
/// there (the first reads from the disk, then from the block cache), after it the keys are absent to every command,
/// from the block cache (no block read, cache hits counted) and without a cache (blocks read), and a write to one
/// starts from nothing. A value copied out of a table by a write before the expiry keeps its expiry. KEYS and DBSIZE
/// (the merge scan, which judges table entries itself) agree.
#[test_case]
fn expiry_of_a_table_value_is_judged_by_every_command() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    let sets = owners.map(Keys::of);
    for &o in &owners {
        run_on(o, set_cache_on, 1 << 20).expect("run_on");
    }
    let base = time::wall::wall_ms();
    let (at, later) = (base + HOUR, base + 1000 * HOUR);
    for k in &sets {
        let vals: Vec<(&Vec<u8>, Vec<u8>, u64)> =
            k.timed().map(|key| (key, k.val(key), at)).chain(k.l.iter().map(|key| (key, k.val(key), later))).collect();
        put_timed(&vals.iter().map(|(key, v, e)| (key.as_slice(), v.as_slice(), *e)).collect::<Vec<_>>());
        expect(&cmd(&[b"SET", &k.p, b"plain"]), OK, "SET");
    }
    flush_to_tables(&owners);

    // Before the expiry.
    for (k, &o) in sets.iter().zip(&owners) {
        let what = &format!("core {o}, before the expiry");
        let (r, b, l) = (&k.r, &k.b, &k.l);
        let s0 = lsm_info(o).stats;
        let mut s = Script::default();
        s.add(&[b"GET", &r[0]], &bulk(&k.val(&r[0]))).add(&[b"EXISTS", &r[0]], &int(1));
        let (v0, v1, lasting) = (k.val(&r[0]), k.val(&r[1]), k.val(&l[0]));
        let all = array([Some(&v0[..]), Some(&lasting[..]), Some(&b"plain"[..]), None, Some(&v1[..])]);
        s.many(b"MGET", &[&r[0], &l[0], &k.p, &k.missing, &r[1]], &all);
        s.many(b"EXISTS", &[&r[0], &r[1], &l[0], &k.missing], &int(3));
        s.add(&[b"DEL", &b[0]], &int(1));
        s.add(&[b"APPEND", &b[1], b"+x"], &int(k.val(&b[1]).len() + 2));
        s.add(&[b"INCR", &b[2]], &int(11));
        s.add(&[b"GETSET", &b[3], b"new"], &bulk(&k.val(&b[3]))).add(&[b"DEL", &b[3]], &int(1));
        s.add(&[b"SET", &b[4], b"no", b"NX"], NIL);
        s.many(b"DEL", &[&b[5], &b[6], &l[1], &k.missing], &int(3));
        s.input.extend(msetnx(&[b[7].clone(), k.fresh.clone()], b"nx"));
        s.want.extend(int(0));
        // Every block the later phases read is in the cache from here on.
        for key in k.c.iter().chain(&k.d).chain(&k.x).chain(l) {
            let there = *key != l[1];
            s.add(&[b"GET", key], &if there { bulk(&k.val(key)) } else { NIL.to_vec() });
        }
        s.run(what);
        let s1 = lsm_info(o).stats;
        assert!(s1.blocks_read > s0.blocks_read, "{what}: nothing was read from the disk: {s1:?}");
        expect(&cmd(&[b"GET", &r[1]]), &bulk(&k.val(&r[1])), what);
        let s2 = lsm_info(o).stats;
        assert!(
            s2.blocks_read == s1.blocks_read && s2.cache_hits > s1.cache_hits,
            "{what}: not from the cache: {s2:?}"
        );
    }
    let [a, z] = &sets;
    let mut s = Script::default();
    s.many(b"EXISTS", &[&a.x[0], &z.x[0], &a.l[4], &z.l[4], &a.missing], &int(4));
    s.input.extend(msetnx(&[a.x[2].clone(), z.x[2].clone()], b"nx"));
    s.want.extend(int(0));
    s.run("both cores, before the expiry");
    let gone = |k: &Keys, key: &Vec<u8>| [&k.b[0], &k.b[3], &k.b[5], &k.b[6], &k.l[1]].contains(&key);
    let mut all: Vec<Vec<u8>> = sets
        .iter()
        .flat_map(|k| k.timed().chain(&k.l).chain([&k.p]).filter(move |key| !gone(k, key)))
        .cloned()
        .collect();
    all.sort();
    assert_eq!(all.len(), 2 * 34);
    assert_eq!(names(&keys_matching(b"exp-cmd-*")), names(&all), "KEYS before the expiry");
    expect(&cmd(&[b"DBSIZE"]), &int(all.len()), "DBSIZE before the expiry");

    advance_to(at);

    // After it, from the block cache: no block is read.
    let mut live: Vec<Vec<u8>> =
        sets.iter().flat_map(|k| [&k.l[0], &k.l[2], &k.l[3], &k.l[4], &k.p]).cloned().collect();
    live.sort();
    assert_eq!(names(&keys_matching(b"exp-cmd-*")), names(&live), "KEYS after the expiry");
    expect(&cmd(&[b"DBSIZE"]), &int(live.len()), "DBSIZE after the expiry");
    for (k, &o) in sets.iter().zip(&owners) {
        let what = &format!("core {o}, after the expiry, from the cache");
        // What a write copied out of a table before the expiry kept its expiry (it is in a second table by now: the
        // scans above froze the store it was in); a refused write left the table's value as it was. These reads
        // also put that table's block into the cache.
        let mut s = Script::default();
        s.add(&[b"GET", &k.b[1]], NIL).add(&[b"GET", &k.b[2]], NIL).add(&[b"GET", &k.b[4]], NIL);
        s.add(&[b"GET", &k.b[7]], NIL);
        s.run(what);
        let s0 = lsm_info(o).stats;
        after_the_expiry(k, &k.c, 2).run(what);
        let s1 = lsm_info(o).stats;
        assert_eq!(s1.blocks_read, s0.blocks_read, "{what}: a block was read: {s1:?}");
        assert!(s1.cache_hits >= s0.cache_hits + 12, "{what}: {} cache hits", s1.cache_hits - s0.cache_hits);
    }
    let mut s = Script::default();
    s.many(b"EXISTS", &[&a.x[0], &z.x[0], &a.l[4], &z.l[4], &a.missing], &int(2));
    let (la, lz) = (a.val(&a.l[4]), z.val(&z.l[4]));
    s.many(b"MGET", &[&a.x[0], &z.x[0], &a.l[4], &z.l[4]], &array([None, None, Some(&la[..]), Some(&lz[..])]));
    s.many(b"DEL", &[&a.x[1], &z.x[1], &a.l[4], &z.l[4]], &int(2));
    s.input.extend(msetnx(&[a.x[2].clone(), z.x[2].clone()], b"nx"));
    s.want.extend(int(1));
    s.add(&[b"GET", &a.x[2]], &bulk(b"nx")).add(&[b"GET", &z.x[2]], &bulk(b"nx"));
    s.run("both cores, after the expiry");

    // And without a cache: every table read goes to the disk.
    for (k, &o) in sets.iter().zip(&owners) {
        let what = &format!("core {o}, after the expiry, from the disk");
        run_on(o, set_cache_on, 0).expect("run_on");
        let s0 = lsm_info(o).stats;
        after_the_expiry(k, &k.d, 3).run(what);
        let s1 = lsm_info(o).stats;
        assert!(s1.blocks_read >= s0.blocks_read + 12, "{what}: {} blocks read", s1.blocks_read - s0.blocks_read);
        assert_eq!(s1.cache_hits, 0, "{what}: a cache hit without a cache");
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// An expired value in a newer table hides the live copy in an older one (ADR 0013: "it still hides older copies"),
/// read from the disk and from the block cache, by one-key and multi-key commands, MGET and scans.
#[test_case]
fn expiry_an_expired_table_value_hides_the_older_copy_below_it() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    let k = owners.map(|o| keys_of(o, 1, "exp-hide").remove(0));
    let live = owners.map(|o| keys_of(o, 1, "exp-hide-live").remove(0));
    for &o in &owners {
        run_on(o, set_cache_on, 1 << 20).expect("run_on");
    }
    let at = time::wall::wall_ms() + HOUR;
    // The older copies, without an expiry, in a table of their own.
    expect(&[cmd(&[b"SET", &k[0], b"old"]), cmd(&[b"SET", &k[1], b"old"])].concat(), &OK.repeat(2), "SET");
    flush_to_tables(&owners);
    put_timed(&[(&k[0], b"new", at), (&k[1], b"new", at)]);
    expect(&[cmd(&[b"SET", &live[0], b"live"]), cmd(&[b"SET", &live[1], b"live"])].concat(), &OK.repeat(2), "SET");
    flush_to_tables(&owners);
    for &o in &owners {
        let i = lsm_info(o);
        assert!(i.tables >= 2, "core {o}: the two copies are not in two tables: {i:?}");
    }
    expect(&[cmd(&[b"GET", &k[0]]), cmd(&[b"GET", &k[1]])].concat(), &bulk(b"new").repeat(2), "before the expiry");
    advance_to(at);
    // Two rounds, each with its own assertions: the first is served by the block cache alone (the reads above put
    // the newer table's block there, and no lookup goes past the expired value into the older table), the second,
    // without a cache, by the disk alone. So a path that loses the expiry fails in its own round.
    for (n, round) in ["from the cache", "from the disk"].into_iter().enumerate() {
        let before = owners.map(|o| lsm_info(o).stats);
        let mut s = Script::default();
        s.add(&[b"GET", &k[0]], NIL).add(&[b"GET", &k[1]], NIL);
        s.add(&[b"EXISTS", &k[0]], &int(0)).add(&[b"EXISTS", &k[1]], &int(0));
        s.many(b"EXISTS", &[&k[0], &k[1], &live[0]], &int(1));
        s.many(b"MGET", &[&k[0], &live[1], &k[1]], &array([None, Some(&b"live"[..]), None]));
        s.run(round);
        for (&o, s0) in owners.iter().zip(&before) {
            let s1 = lsm_info(o).stats;
            let (read, hits) = (s1.blocks_read - s0.blocks_read, s1.cache_hits);
            if n == 0 {
                assert_eq!(read, 0, "core {o}, {round}: {read} blocks read from the disk");
                assert!(hits >= s0.cache_hits + 4, "core {o}, {round}: {} cache hits", hits - s0.cache_hits);
            } else {
                assert!(read >= 4 && hits == 0, "core {o}, {round}: {read} blocks read, {hits} cache hits");
            }
        }
        let mut want = live.to_vec();
        want.sort();
        assert_eq!(names(&keys_matching(b"exp-hide*")), names(&want), "KEYS, {round}");
        expect(&cmd(&[b"DBSIZE"]), &int(2), round);
        for &o in &owners {
            run_on(o, set_cache_on, 0).expect("run_on");
        }
    }
    // A write starts from nothing, not from the older copy.
    let mut s = Script::default();
    s.add(&[b"APPEND", &k[0], b"x"], &int(1)).add(&[b"GET", &k[0]], &bulk(b"x")).add(&[b"DEL", &k[1]], &int(0));
    s.run("writes");
    wait_quiet(&mut [], &mut Shared::new());
}

/// Keys and what each reads as (`None`: nil).
type Reads = Vec<(Vec<u8>, Option<&'static [u8]>)>;

/// One multi-key job whose first table reads see a value alive and whose run comes after that value's expiry.
struct Pause {
    kind: &'static str,
    c: usize,
    /// The expiry that passes during the pause.
    at: u64,
    timed: Vec<(Vec<u8>, u64)>,
    input: Vec<u8>,
    want: Vec<u8>,
    /// What the job leaves.
    after: Reads,
}

const PAUSES: [&str; 7] = ["exists", "del", "del-walk", "msetnx", "msetnx-check", "min", "repeat"];

impl Pause {
    /// The job's keys on core `c`: the timed one first, then 70 that nothing has (the job pauses after 63 keys), then
    /// one with a far expiry.
    fn new(c: usize, kind: &'static str, at: u64, later: u64) -> Pause {
        let k = |group: &str, n: usize| keys_of(c, n, &format!("exp-pause-{kind}-{group}"));
        let (t, fill, last) = (k("t", 2), k("fill", 70), k("last", 1).remove(0));
        let other = keys_of((c + 1) % cpu_count(), 1, &format!("exp-pause-{kind}-other")).remove(0);
        let keys = |first: &[&Vec<u8>], end: &[&Vec<u8>]| -> Vec<Vec<u8>> {
            first.iter().copied().chain(&fill).chain(end.iter().copied()).cloned().collect()
        };
        let name = |name: &[u8], keys: &[Vec<u8>]| multi(name, &keys.iter().collect::<Vec<_>>());
        let mut timed = vec![(t[0].clone(), at), (last.clone(), later)];
        let (input, want, after): (_, _, Reads) = match kind {
            // Only the key with the far expiry is there.
            "exists" => (name(b"EXISTS", &keys(&[&t[0]], &[&last])), int(1), vec![(last.clone(), Some(&b"timed"[..]))]),
            "del" => (name(b"DEL", &keys(&[&t[0]], &[&last])), int(1), vec![(t[0].clone(), None), (last, None)]),
            // Over two cores (a walk): this core's part is a write that takes a hold; the other core's key is there.
            "del-walk" => {
                timed.push((other.clone(), later));
                (
                    name(b"DEL", &keys(&[&t[0]], &[&last, &other])),
                    int(2),
                    vec![(t[0].clone(), None), (last, None), (other, None)],
                )
            }
            // No key exists once the timed one has expired: all are set.
            "msetnx" => (
                msetnx(&keys(&[&t[0]], &[]), b"nx"),
                int(1),
                vec![(t[0].clone(), Some(&b"nx"[..])), (fill[69].clone(), Some(&b"nx"[..]))],
            ),
            // Over two cores: this core's part is a check that takes a hold, the writes come under it.
            "msetnx-check" => (
                msetnx(&keys(&[&t[0]], &[&other]), b"nx"),
                int(1),
                vec![(t[0].clone(), Some(&b"nx"[..])), (fill[69].clone(), Some(&b"nx"[..])), (other, Some(&b"nx"[..]))],
            ),
            // The later expiry is noted first, the one that passes second: the job must keep the smaller.
            "min" => {
                timed = vec![(t[0].clone(), later), (t[1].clone(), at)];
                (name(b"EXISTS", &keys(&[&t[0], &t[1]], &[])), int(1), vec![(t[1].clone(), None)])
            }
            // The same key before the pause (alive) and after it (expired): it is absent at both places.
            _ => (name(b"EXISTS", &keys(&[&t[0]], &[&t[0]])), int(0), vec![(t[0].clone(), None)]),
        };
        Pause { kind, c, at, timed, input, want, after }
    }

    fn put(&self) {
        let items: Vec<(&[u8], &[u8], u64)> =
            self.timed.iter().map(|(k, e)| (k.as_slice(), &b"timed"[..], *e)).collect();
        put_timed(&items);
    }

    /// Sends the job, moves the clock past the expiry while it pauses between its keys, and lets it go on: it
    /// answers as of its run, after reading again exactly once.
    fn run(&self, sh: &mut Shared) {
        let (c, what) = (self.c, &format!("{}, core {}", self.kind, self.c));
        let stale = jobs_stats(c).stale_bits;
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        l.until(sh, &self.input, "the pause", |_| PACE_HELD[c].load(Ordering::SeqCst) == 1);
        assert!(time::wall::wall_ms() < self.at, "{what}: the expiry passed before the job's first reads");
        advance_to(self.at);
        passes(&mut l, sh, 10);
        assert!(l.out.is_empty(), "{what}: answered during its pause");
        assert_eq!(PACE_HELD[c].load(Ordering::SeqCst), 1, "{what}: the job left its pause");
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.answers(sh, b"", &self.want, what);
        // The notes ran out once and the job read again once: an expired value noted as existing would run out
        // again and again (and never answer).
        assert_eq!(jobs_stats(c).stale_bits, stale + 1, "{what}: forced re-reads");
        let mut s = Script::default();
        for (key, v) in &self.after {
            s.add(&[b"GET", key], &v.map_or(NIL.to_vec(), bulk));
        }
        s.run(what);
    }
}

/// The expiry passes between a multi-key job's table reads and its run (the job pauses between its keys; the clock
/// is moved meanwhile): EXISTS, DEL (in one step and as a walk's part that takes a hold) and MSETNX (in one step and
/// as a check that takes a hold), on this core and on another, answer as of the run. The job's notes ran out
/// ([`jobs::bits`]) and it read its keys again, once; the smallest expiry counts whatever the order of the keys; a
/// key named twice is absent at both places.
#[test_case]
fn expiry_passes_between_a_multi_key_jobs_reads_and_its_run() {
    let _s = Session::start();
    let me = get_cpu_id();
    let base = time::wall::wall_ms();
    let later = base + 1000 * HOUR;
    let cases: Vec<Pause> = [me, (me + 1) % cpu_count()]
        .into_iter()
        .flat_map(|c| PAUSES.map(|kind| (c, kind)))
        .enumerate()
        .map(|(i, (c, kind))| Pause::new(c, kind, base + (i as u64 + 1) * HOUR, later))
        .collect();
    cases.iter().for_each(Pause::put);
    let sync: Vec<Vec<u8>> = (0..cpu_count()).map(|c| keys_of(c, 1, "exp-pause-sync").remove(0)).collect();
    expect(&sync.iter().flat_map(|k| cmd(&[b"SET", k, b"s"])).collect::<Vec<u8>>(), &OK.repeat(sync.len()), "SET");
    flush_to_tables(&[me, (me + 1) % cpu_count()]);
    let mut sh = Shared::new();
    for case in &cases {
        case.run(&mut sh);
    }
    wait_quiet(&mut [], &mut sh);
}

/// MGET: a value read from a table before its expiry and the part built after it (the job pauses between its keys)
/// is nil, at both places of a key named twice: the copy the reader keeps carries the table's expiry. A value that
/// has already expired when it is read is neither copied nor charged.
#[test_case]
fn expiry_passes_between_an_mgets_read_and_its_part() {
    let _s = Session::start();
    let me = get_cpu_id();
    let base = time::wall::wall_ms();
    let big = vec![b'm'; 3000];
    let cost = kvstore::heap_cost(kvstore::Value::footprint_of(big.len()));
    let cores = [me, (me + 1) % cpu_count()];
    let keys: Vec<Vec<Vec<u8>>> = cores
        .iter()
        .map(|&c| {
            let k = |group: &str, n: usize| keys_of(c, n, &format!("exp-mget-{group}"));
            // The timed key is named twice: the second mention shares the first one's read.
            [k("t", 1), k("fill", 70), k("last", 1), k("t", 1)].concat()
        })
        .collect();
    for (i, k) in keys.iter().enumerate() {
        put_timed(&[(&k[0], &big, base + (i as u64 + 1) * HOUR), (&k[71], b"lasting", base + 1000 * HOUR)]);
        let sync = keys_of(cores[i], 1, "exp-mget-sync").remove(0);
        expect(&cmd(&[b"SET", &sync, b"s"]), OK, "SET");
    }
    flush_to_tables(&cores);
    let mut sh = Shared::new();
    for (i, (k, &c)) in keys.iter().zip(&cores).enumerate() {
        let at = base + (i as u64 + 1) * HOUR;
        assert_eq!((k.len(), &k[72]), (73, &k[0]));
        let want = array((0..73).map(|j| (j == 71).then_some(&b"lasting"[..])));
        let (stale, refused) = (jobs_stats(c).stale_bits, gather::refused(c));
        // Read alive (copied and charged), built after the expiry.
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &mget(k), "the pause", |_| PACE_HELD[c].load(Ordering::SeqCst) == 1);
        assert!(time::wall::wall_ms() < at, "core {c}: the expiry passed before the read");
        assert_eq!(gather::charged(c), cost, "core {c}: the live value was not copied");
        advance_to(at);
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.answers(&mut sh, b"", &want, &format!("core {c}: read before the expiry, built after it"));
        no_charge("read before the expiry");
        // Read after the expiry: nothing is copied.
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &mget(k), "the pause", |_| PACE_HELD[c].load(Ordering::SeqCst) == 1);
        assert_eq!(gather::charged(c), 0, "core {c}: an expired value was copied and charged");
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.answers(&mut sh, b"", &want, &format!("core {c}: read after the expiry"));
        no_charge("read after the expiry");
        // An MGET's job keeps its reads with the reader: no bits, nothing to run out.
        assert_eq!((jobs_stats(c).stale_bits, gather::refused(c)), (stale, refused), "core {c}");
    }
    wait_quiet(&mut [], &mut sh);
}

/// A multi-key write that read its keys (one alive with an expiry), then found no room and parked: the expiry
/// passes while it is parked. Run again once there is room, its notes have run out and it reads again. A DEL (of
/// that key and a lasting one, on this core) deletes only the key that is still there; an MSETNX (of that key and
/// one that nothing has, on another core) finds no key and sets both.
#[test_case]
fn expiry_passes_while_a_multi_key_job_is_parked_for_room() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let base = time::wall::wall_ms();
    for (n, c) in [me, (me + 1) % cpu_count()].into_iter().enumerate() {
        let nx = n == 1;
        let what = &format!("{}, core {c}", if nx { "MSETNX" } else { "DEL" });
        let at = base + (n as u64 + 1) * HOUR;
        let k = |group: &str| keys_of(c, 1, &format!("exp-park-{group}")).remove(0);
        let (t, last, sync, fresh) = (k("t"), k("last"), k("sync"), k("fresh"));
        put_timed(&[(&t, b"timed", at), (&last, b"lasting", base + 1000 * HOUR)]);
        expect(&cmd(&[b"SET", &sync, b"s"]), OK, "SET");
        flush_to_tables(&[c]);
        // No cache: the job's first read waits at the device read (`READ_PAUSE`) while the core fills up.
        run_on(c, set_cache_on, 0).expect("run_on");
        lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
        lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
        let mut sh = Shared::new();
        // The table keys the job reads from the disk before it parks, and its answer.
        let (input, reads, want) = if nx {
            (msetnx(&[t.clone(), fresh.clone()], b"nx"), 1, int(1))
        } else {
            (del(&[t.clone(), last.clone()]), 2, int(1))
        };
        let mut cl = vec![Client::small(input)];
        until(&mut cl, &mut sh, "the job's first table read", |_| lsm::READ_PAUSED[c].load(Ordering::SeqCst));
        let fill = keys_of(c, 400, "exp-park-fill");
        cl.push(Client::new(fill.iter().flat_map(|key| cmd(&[b"SET", key, &value(key, 0)])).collect()));
        let parked = lsm_info(c).stats.parked;
        until(&mut cl, &mut sh, "the core to park writes", |_| {
            let i = lsm_info(c);
            i.stats.parked > parked && i.frozen >= MAX_FROZEN
        });
        assert!(cl[0].out.is_empty(), "{what}: answered before its reads");
        let read = lsm_info(c).stats.blocks_read;
        // Its reads see the timed key alive; its run finds no room.
        lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
        until(&mut cl, &mut sh, "the job to park", |_| jobs_on(c).parked >= 1);
        let reread = lsm_info(c).stats.blocks_read;
        assert!(reread >= read + reads, "{what}: parked before it had read its keys");
        assert!(time::wall::wall_ms() < at, "{what}: the expiry passed before the job parked");
        let stale = jobs_stats(c).stale_bits;
        advance_to(at);
        drive(&mut cl, &mut sh, 50);
        assert!(cl[0].out.is_empty() && jobs_on(c).parked >= 1, "{what}: ran without room");
        lsm::FLUSH_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        until(&mut cl, &mut sh, "the replies", |cl| one_reply(&cl[0].out) && cl[1].out.len() >= 5 * fill.len());
        assert_eq!(cl[0].out, want, "{what}: the parked job took the expired key for a live one");
        assert_eq!(cl[1].out, OK.repeat(fill.len()), "{what}");
        assert_eq!(jobs_stats(c).stale_bits, stale + 1, "{what}: forced re-reads");
        assert!(lsm_info(c).stats.blocks_read > reread, "{what}: the job did not read its keys again");
        let mut s = Script::default();
        if nx {
            s.add(&[b"GET", &t], &bulk(b"nx")).add(&[b"GET", &fresh], &bulk(b"nx"));
            s.add(&[b"GET", &last], &bulk(b"lasting"));
        } else {
            s.add(&[b"GET", &t], NIL).add(&[b"GET", &last], NIL);
        }
        s.run(what);
        wait_quiet(&mut cl, &mut sh);
    }
}

/// What `bits` says about position `i`: `Some(exists)`, `None` if nothing is noted.
fn noted(bits: &jobs::Bits, i: usize) -> Option<bool> {
    match bits.state(i) {
        None => None,
        Some(TableState::Absent) => Some(false),
        // Judged already: handed on as a value that cannot expire.
        Some(TableState::Value { data, expiry }) => {
            assert!(data.is_empty() && expiry == 0);
            Some(true)
        }
        Some(TableState::Deleted) => panic!("a multi-key job's bits never say deleted"),
    }
}

/// A hold of this core over `key`, as a part that ran and holds: its job is where the notes below go.
fn a_holding_job(key: &[u8]) -> jobs::Hold {
    let (p, waiting) = reserve_hold(&SeqKeys::One(hasher().hash(key))).expect("a hold");
    assert!(!waiting, "the key is held");
    match hold_ran(p, Op::NoneExist, Outcome::Int(1)) {
        Outcome::Held { hold, .. } => hold,
        o => panic!("the part does not hold: {o:?}"),
    }
}

/// The notes of a multi-key job (`jobs::note_known`, `jobs::bits`), on the boot CPU, whose cached time moves only
/// when the test says so. A value is noted as it is at the note's time (expired exactly at its expiry); the job
/// keeps the smallest expiry of the live ones whatever the order; the notes are good while the cached time is before
/// it; exactly when it is reached the notes of existing values are forgotten, all of them and once, and the notes of
/// absent keys stay (they stay true). A write under the hold and a new use of the job start without notes and
/// without an expiry to run out.
#[test_case]
fn expiry_notes_of_a_multi_key_job_run_out_exactly_at_the_smallest_expiry() {
    use kvstore::value::expired;
    setup();
    assert!(!expired(0, u64::MAX) && !expired(5, 4) && expired(5, 5) && expired(5, 6) && !expired(u64::MAX, 5));
    let key = keys_of(get_cpu_id(), 1, "exp-notes").remove(0);
    let holds = jobs::inspect().holds;
    let stale_bits = || jobs::stats().stale_bits;
    let hold = a_holding_job(&key);
    let id = hold.id;
    let at = [0, 1, 2, 3, 4, 5, 6, 7, 70, 71];
    let mut tries = 0;
    loop {
        tries += 1;
        assert!(tries <= 1000, "the clock never stood still for one try");
        let now = reactor::refresh_now();
        let (early, late) = (now + 1, now + HOUR);
        let stale = stale_bits();
        jobs::note_known(id, 0, None);
        jobs::note_known(id, 1, Some(0));
        jobs::note_known(id, 2, Some(late));
        jobs::note_known(id, 3, Some(early));
        jobs::note_known(id, 4, Some(late + 1));
        // Expired at the note: exactly at its expiry, and before.
        jobs::note_known(id, 5, Some(now));
        jobs::note_known(id, 6, Some(now - 1));
        jobs::note_known(id, 70, Some(late));
        let bits = jobs::bits(id);
        let t = Some(true);
        let f = Some(false);
        assert_eq!(at.map(|i| noted(&bits, i)), [f, t, t, t, t, f, f, None, t, None], "one ms before the expiry");
        assert_eq!((stale_bits(), reactor::now_ms()), (stale, now));
        // One millisecond on, the cached time is the smallest expiry (if the real clock did not tick as well).
        time::wall::advance_for_test(1);
        let then = reactor::refresh_now();
        // The absent ones (never there, or expired at their note) stay noted; every existing one is forgotten,
        // also those whose expiry is still ahead or that have none.
        let left = [f, None, None, None, None, f, f, None, None, None];
        let bits = jobs::bits(id);
        assert_eq!(at.map(|i| noted(&bits, i)), left, "at the expiry ({then}, the expiry is {early})");
        assert_eq!(stale_bits(), stale + 1);
        // Forgotten for good: nothing runs out a second time.
        assert_eq!(at.map(|i| noted(&jobs::bits(id), i)), left);
        assert_eq!(stale_bits(), stale + 1);
        if then == early {
            break;
        }
    }
    info!("    the notes ran out exactly at the expiry in try {tries}");

    // A write under the hold (MSETNX's second pass) starts without the notes of the check that took it.
    let now = reactor::refresh_now();
    jobs::note_known(id, 0, Some(now + 1));
    jobs::note_known(id, 1, None);
    let (p, applied) = jobs::begin_apply(hold, Message::new(0, 0), Target::Local).expect("the hold");
    assert_eq!(applied, id);
    time::wall::advance_for_test(2);
    reactor::refresh_now();
    let stale = stale_bits();
    jobs::note_known(id, 2, Some(0));
    assert_eq!([0, 1, 2].map(|i| noted(&jobs::bits(id), i)), [None, None, Some(true)], "after begin_apply");
    assert_eq!(stale_bits(), stale, "begin_apply kept the check's expiry");
    jobs::complete(id, Outcome::Err(Fail::Internal));
    assert!(jobs::take(p).is_some(), "the write's answer");

    // A job used again starts without the notes, and the expiry, of its last use.
    let hold = a_holding_job(&key);
    let now = reactor::refresh_now();
    jobs::note_known(hold.id, 0, Some(now + 1));
    jobs::unhold(hold);
    time::wall::advance_for_test(2);
    reactor::refresh_now();
    let again = a_holding_job(&key);
    assert_eq!(again.id, hold.id, "the test needs the job it left its notes on");
    let stale = stale_bits();
    jobs::note_known(again.id, 1, Some(0));
    assert_eq!([0, 1].map(|i| noted(&jobs::bits(again.id), i)), [None, Some(true)], "a job used again");
    assert_eq!(stale_bits(), stale, "a job used again kept its last use's expiry");
    jobs::unhold(again);
    assert_eq!(jobs::inspect().holds, holds, "a hold of the test is left");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer, roadmap 8.2b-ii)

/// Writes over table values around their expiry, then a "reboot" of their owners (log and tables recovered, the
/// records replayed over the tables): a write before the expiry kept the value's expiry (the key is gone after it,
/// also after the replay), a write after it started from nothing and is what the replay brings back (not the expired
/// base it found in the tables), and an expired value nobody wrote stays absent, to the commands and to the scans.
#[test_case]
fn expiry_writes_over_expired_table_values_survive_a_restart() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    let base = time::wall::wall_ms();
    let (at, later) = (base + HOUR, base + 1000 * HOUR);
    let sets = owners.map(|o| keys_of(o, 9, "exp-restart"));
    for k in &sets {
        let mut items: Vec<(&[u8], &[u8], u64)> = k[..7].iter().map(|key| (key.as_slice(), &b"10"[..], at)).collect();
        items.push((&k[7], b"lasting", later));
        put_timed(&items);
        expect(&cmd(&[b"SET", &k[8], b"plain"]), OK, "SET");
    }
    flush_to_tables(&owners);
    // Before the expiry: the new values keep the expiry of the table values they were made from.
    for k in &sets {
        let mut s = Script::default();
        s.add(&[b"APPEND", &k[0], b"+x"], &int(4)).add(&[b"INCR", &k[1]], &int(11));
        s.run("before the expiry");
    }
    advance_to(at);
    // After it: every write starts from nothing.
    for k in &sets {
        let mut s = Script::default();
        s.add(&[b"APPEND", &k[2], b"+x"], &int(2)).add(&[b"INCR", &k[3]], &int(1));
        s.add(&[b"GETSET", &k[4], b"new"], NIL).add(&[b"SET", &k[5], b"yes", b"NX"], OK);
        s.run("after the expiry");
    }
    let check = |what: &str| {
        for k in &sets {
            let mut s = Script::default();
            s.add(&[b"GET", &k[0]], NIL).add(&[b"GET", &k[1]], NIL);
            s.add(&[b"GET", &k[2]], &bulk(b"+x")).add(&[b"GET", &k[3]], &bulk(b"1"));
            s.add(&[b"GET", &k[4]], &bulk(b"new")).add(&[b"GET", &k[5]], &bulk(b"yes"));
            s.add(&[b"GET", &k[6]], NIL).add(&[b"GET", &k[7]], &bulk(b"lasting"));
            s.add(&[b"GET", &k[8]], &bulk(b"plain"));
            s.run(what);
        }
    };
    // No scan before the restart: the six writes of each core are in its log only, for the replay.
    check("before the restart");
    for &o in &owners {
        assert_eq!(run_on(o, in_memory_here, 0), Ok(6), "core {o}: the writes are not in its active store");
        let replayed = recover(o);
        assert!(replayed >= 6, "core {o}: {replayed} records replayed, the test wrote 6");
        let i = lsm_info(o);
        assert!(i.tables >= 1, "core {o}: no table recovered: {i:?}");
    }
    // The clock is still past the expiry, as after a reboot later than it.
    check("after the restart");
    let mut live: Vec<Vec<u8>> =
        sets.iter().flat_map(|k| [&k[2], &k[3], &k[4], &k[5], &k[7], &k[8]]).cloned().collect();
    live.sort();
    assert_eq!(names(&keys_matching(b"exp-restart*")), names(&live), "KEYS after the restart");
    expect(&cmd(&[b"DBSIZE"]), &int(live.len()), "DBSIZE after the restart");
    // The log goes on: a write on a replayed value, and on a key that expired in the tables.
    for k in &sets {
        let mut s = Script::default();
        s.add(&[b"APPEND", &k[2], b"+y"], &int(4)).add(&[b"APPEND", &k[6], b"z"], &int(1));
        s.run("writes after the restart");
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// A client connection run as a task on another core: one pipelined input, and what came back once it was as long as
/// the wanted replies (or after 30 s).
struct Far {
    input: Vec<u8>,
    want: usize,
    out: UnsafeCell<Vec<u8>>,
    done: AtomicBool,
}

// SAFETY: `out` is written only by the client's task, before it sets `done` (Release); the test reads it only after
// it saw `done` (Acquire). The other fields are never written after the task was started.
unsafe impl Sync for Far {}

/// The task of a [`Far`] client (`arg`: the leaked `Far`).
async fn far_client(arg: usize) {
    // SAFETY: `arg` is a leaked `&'static Far` (`run_far`).
    let far = unsafe { &*(arg as *const Far) };
    // Boxed: the task slot holds only the future's small state.
    let mut conn = Box::new(Conn::new(cpu_count()));
    let mut sh = Box::new(Shared::new());
    let mut pipe = Box::new(MemPipe::new(4096, usize::MAX));
    let deadline = time::now() + Duration::from_secs(30);
    let (mut fed, mut out) = (0, Vec::new());
    while (fed < far.input.len() || out.len() < far.want || conn.queued() > 0 || conn.parts_held() > 0)
        && time::now() < deadline
    {
        fed += pipe.feed(&far.input[fed..]);
        conn.poll(&mut *pipe, &mut sh);
        sh.flush_releases();
        out.append(&mut pipe.tx);
        YieldNow(false).await;
    }
    while sh.pending_releases() > 0 && time::now() < deadline {
        sh.flush_releases();
        YieldNow(false).await;
    }
    // SAFETY: only this task touches `out` until `done` is set (below).
    unsafe { *far.out.get() = out };
    far.done.store(true, Ordering::Release);
}

/// Runs `script` on a connection of core `core` (not this one) and checks its replies.
fn run_far(core: usize, script: &Script, what: &str) {
    assert_ne!(core, get_cpu_id());
    // Leaked (a few hundred bytes per call): the task may outlive a failed test's frame.
    let far: &'static Far = Box::leak(Box::new(Far {
        input: script.input.clone(),
        want: script.want.len(),
        out: UnsafeCell::new(Vec::new()),
        done: AtomicBool::new(false),
    }));
    reactor::spawn_on(core, far_client, far as *const Far as usize).expect("spawn_on");
    until(&mut [], &mut Shared::new(), what, |_| far.done.load(Ordering::Acquire));
    // SAFETY: `done` was seen set: the task wrote `out` before and never touches it again.
    let out = unsafe { &*far.out.get() };
    assert!(
        out == &script.want,
        "{what}, from core {core}: got {:?}, want {:?}",
        alloc::string::String::from_utf8_lossy(&out[..out.len().min(400)]),
        alloc::string::String::from_utf8_lossy(&script.want[..script.want.len().min(400)])
    );
}

/// The client on another core than the owners: a connection of the last core asks for table values of every core
/// (the boot CPU's among them, which then answers a remote requester, and its own, run on an AP's local path), one
/// key at a time and keys of every core in one request. Before the expiry they are there, after it they are absent,
/// and the writes start from nothing.
#[test_case]
fn expiry_of_a_table_value_is_judged_for_a_client_on_another_core() {
    let _s = Session::start();
    let cores = cpu_count();
    let far = cores - 1;
    assert!(cores >= 3 && far != get_cpu_id(), "needs 3 cores: the client's, the boot CPU and a third");
    let base = time::wall::wall_ms();
    let (at, later) = (base + HOUR, base + 1000 * HOUR);
    let group =
        |g: &str| -> Vec<Vec<u8>> { (0..cores).map(|o| keys_of(o, 1, &format!("exp-far-{g}")).remove(0)).collect() };
    // Per owner: read only, written after the expiry, MSETNX's, with the far expiry, without one.
    let (t, w, n, l, p) = (group("t"), group("w"), group("n"), group("l"), group("p"));
    for o in 0..cores {
        put_timed(&[(&t[o], b"timed", at), (&w[o], b"timed", at), (&n[o], b"timed", at), (&l[o], b"lasting", later)]);
    }
    expect(&p.iter().flat_map(|k| cmd(&[b"SET", k, b"plain"])).collect::<Vec<u8>>(), &OK.repeat(cores), "SET");
    flush_to_tables(&(0..cores).collect::<Vec<_>>());
    let all = |groups: &[&Vec<Vec<u8>>]| -> Vec<Vec<u8>> { groups.iter().flat_map(|g| g.iter().cloned()).collect() };
    fn refs(keys: &[Vec<u8>]) -> Vec<&Vec<u8>> {
        keys.iter().collect()
    }

    let mut s = Script::default();
    for o in 0..cores {
        s.add(&[b"GET", &t[o]], &bulk(b"timed")).add(&[b"EXISTS", &w[o]], &int(1));
    }
    let (tl, tlp) = (all(&[&t, &l]), all(&[&t, &l, &p]));
    s.many(b"EXISTS", &refs(&tl), &int(2 * cores));
    let timed = (0..cores).map(|_| Some(&b"timed"[..]));
    let lasting = (0..cores).map(|_| Some(&b"lasting"[..]));
    let plain = (0..cores).map(|_| Some(&b"plain"[..]));
    s.many(b"MGET", &refs(&tlp), &array(timed.chain(lasting.clone()).chain(plain.clone())));
    s.input.extend(msetnx(&n, b"nx"));
    s.want.extend(int(0));
    run_far(far, &s, "before the expiry");

    advance_to(at);

    let mut s = Script::default();
    for o in 0..cores {
        s.add(&[b"GET", &t[o]], NIL).add(&[b"EXISTS", &t[o]], &int(0)).add(&[b"APPEND", &w[o], b"x"], &int(1));
    }
    s.many(b"EXISTS", &refs(&tl), &int(cores));
    s.many(b"MGET", &refs(&tlp), &array((0..cores).map(|_| None).chain(lasting).chain(plain)));
    s.many(b"DEL", &refs(&tl), &int(cores));
    s.input.extend(msetnx(&n, b"nx"));
    s.want.extend(int(1));
    let (nw, set) = (all(&[&n, &w]), (0..cores).map(|_| Some(&b"nx"[..])));
    s.many(b"MGET", &refs(&nw), &array(set.chain((0..cores).map(|_| Some(&b"x"[..])))));
    // What is left: `w`, `n` and `p` of every core.
    s.add(&[b"DBSIZE"], &int(3 * cores));
    run_far(far, &s, "after the expiry");
    wait_quiet(&mut [], &mut Shared::new());
}

/// Two expiries pass in turn while one multi-key job waits: after the first, the job's notes run out and it reads
/// again, which notes the first key as absent and the second as existing once more, with the second key's expiry as
/// the one to watch; that one passes too before the job runs, so the notes run out a second time and the third read
/// ends it. The job stops only at the tests' gates (its pause between keys, then the device read of its second
/// round, then the pause again), so each expiry passes at a known place.
///
/// Only the keys noted as existing are read again: the second round reads every table key once more (all existed),
/// the third leaves out the first timed key, which the second round noted as absent (counted in blocks read from
/// the disk: there is no cache).
#[test_case]
fn expiry_two_expiries_pass_in_turn_within_one_multi_key_job() {
    let _s = Session::start();
    let me = get_cpu_id();
    let cores = [me, (me + 1) % cpu_count()];
    let base = time::wall::wall_ms();
    struct Case {
        keys: Vec<Vec<u8>>,
        first: u64,
        second: u64,
    }
    let cases: Vec<Case> = cores
        .iter()
        .enumerate()
        .map(|(n, &c)| {
            let k = |group: &str, n: usize| keys_of(c, n, &format!("exp-two-{group}"));
            // Two timed keys, 61 without an expiry (noted as existing, so read again in every round: each round
            // has the 64 keys that bring its pause), and one that will be in memory: the job pauses before its
            // 64th key, which needs no table read, so every table key of a round is read before that round's pause.
            let (t, fill, m) = (k("t", 2), k("fill", 61), k("m", 1));
            let (first, second) = (base + (2 * n as u64 + 1) * HOUR, base + (2 * n as u64 + 2) * HOUR);
            put_timed(&[(&t[0], b"timed", first), (&t[1], b"timed", second)]);
            let input: Vec<u8> = fill.iter().flat_map(|key| cmd(&[b"SET", key, b"f"])).collect();
            expect(&input, &OK.repeat(fill.len()), "SET");
            Case { keys: [t, fill, m].concat(), first, second }
        })
        .collect();
    flush_to_tables(&cores);
    let mut sh = Shared::new();
    for (case, &c) in cases.iter().zip(&cores) {
        let what = &format!("core {c}");
        assert_eq!(case.keys.len(), 64);
        expect(&cmd(&[b"SET", &case.keys[63], b"m"]), OK, "SET");
        // No cache: every read of a timed key is a device read, where `READ_PAUSE` stops the job.
        run_on(c, set_cache_on, 0).expect("run_on");
        let (stale, read) = (jobs_stats(c).stale_bits, lsm_info(c).stats.blocks_read);
        let held = || PACE_HELD[c].load(Ordering::SeqCst);
        let reading = || lsm::READ_PAUSED[c].load(Ordering::SeqCst);

        // The first round reads both keys alive and pauses.
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &multi(b"EXISTS", &case.keys.iter().collect::<Vec<_>>()), "the first pause", |_| held() == 1);
        assert!(time::wall::wall_ms() < case.first, "{what}: the first expiry passed before the first read");
        let round1 = lsm_info(c).stats.blocks_read - read;
        assert!(round1 >= 63, "{what}: the 63 table keys were not read from the disk: {round1} blocks");
        advance_to(case.first);
        // Its run finds the notes run out; the second round stops at its first device read.
        lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.until(&mut sh, b"", "the second round's first read", |_| reading());
        assert!(l.out.is_empty() && held() == 0, "{what}: {:?}", l.out);
        assert_eq!(jobs_stats(c).stale_bits, stale + 1, "{what}: forced re-reads after the first expiry");
        // The second round reads the first key (expired) and the second (alive again) and pauses.
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
        l.until(&mut sh, b"", "the second pause", |_| held() == 1 && !reading());
        passes(&mut l, &mut sh, 10);
        assert!(l.out.is_empty() && held() == 1, "{what}: answered before its second pause ended: {:?}", l.out);
        assert_eq!(jobs_stats(c).stale_bits, stale + 1, "{what}: the notes ran out before the second expiry");
        assert!(time::wall::wall_ms() < case.second, "{what}: the second expiry passed before the second read");
        let round2 = lsm_info(c).stats.blocks_read - read - round1;
        assert_eq!(round2, round1, "{what}: the second round did not read every key noted as existing again");
        advance_to(case.second);
        // The notes run out again; the third round finds neither timed key, and the 61 others and the one in memory.
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.answers(&mut sh, b"", &int(62), what);
        assert_eq!(jobs_stats(c).stale_bits, stale + 2, "{what}: forced re-reads after the second expiry");
        // The first timed key was noted as absent in the second round: the third reads the 62 others only.
        let round3 = lsm_info(c).stats.blocks_read - read - round1 - round2;
        assert_eq!(round3 * 63, round2 * 62, "{what}: {round3} blocks read in the third round, {round2} in the second");
        expect(&[cmd(&[b"GET", &case.keys[0]]), cmd(&[b"GET", &case.keys[1]])].concat(), &NIL.repeat(2), what);
    }
    wait_quiet(&mut [], &mut sh);
}

fn now_here(_: usize) -> u64 {
    reactor::now_ms()
}

/// The boundary through a command: a multi-key job that noted a key as existing and runs in a pass whose cached time
/// is exactly the key's expiry counts it as absent (`now >= expiry`). The job waits in its pause while the clock is
/// put exactly at the expiry, at the start of a millisecond; it is let go at once, and a try counts when the owner's
/// cached time is still the expiry after the answer (the real clock ticks on: other tries only show "absent after
/// the expiry"). Measured: the first try counts under KVM (7 runs of 7), the second or third under TCG (7 runs of
/// 7, where the first try runs cold); 48 tries are allowed.
#[test_case]
fn expiry_a_multi_key_job_run_exactly_at_the_expiry_counts_the_key_as_absent() {
    const TRIES: usize = 48;
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let base = time::wall::wall_ms();
    let k = |group: &str, n: usize| keys_of(c, n, &format!("exp-edge-{group}"));
    let (t, fill, m) = (k("t", TRIES), k("fill", 62), k("m", 1).remove(0));
    let expiry = |i: usize| base + (i as u64 + 1) * HOUR;
    let items: Vec<(&[u8], &[u8], u64)> =
        t.iter().enumerate().map(|(i, key)| (key.as_slice(), &b"timed"[..], expiry(i))).collect();
    put_timed(&items);
    expect(&cmd(&[b"SET", &k("sync", 1)[0], b"s"]), OK, "SET");
    flush_to_tables(&[c]);
    // In memory: the job reads no table between its pause (before its 64th key) and its run.
    expect(&cmd(&[b"SET", &m, b"m"]), OK, "SET");
    let mut sh = Shared::new();
    let mut hit = None;
    for (i, key) in t.iter().enumerate() {
        let at = expiry(i);
        let keys: Vec<&Vec<u8>> = [key].into_iter().chain(&fill).chain([&m]).collect();
        assert_eq!(keys.len(), 64);
        let stale = jobs_stats(c).stale_bits;
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &multi(b"EXISTS", &keys), "the pause", |_| PACE_HELD[c].load(Ordering::SeqCst) == 1);
        assert!(time::wall::wall_ms() < at, "try {i}: the expiry passed before the read");
        // From the start of a millisecond: the clock exactly at the expiry, and the owner's cached time with it.
        let tick = time::wall::wall_ms();
        while time::wall::wall_ms() == tick {
            core::hint::spin_loop();
        }
        time::wall::advance_for_test(at - time::wall::wall_ms());
        let before = run_on(c, refresh_here, 0).expect("run_on");
        assert!(before >= at, "try {i}: core {c}'s cached time {before} did not follow the clock to {at}");
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.until(&mut sh, b"", "the reply", |l| one_reply(&l.out));
        let after = run_on(c, now_here, 0).expect("run_on");
        // Run at a cached time in `before..=after`, none of them before the expiry: only the key in memory counts.
        l.answers(&mut sh, b"", &int(1), &format!("try {i}: run at {before}..={after}, the expiry is {at}"));
        assert_eq!(jobs_stats(c).stale_bits, stale + 1, "try {i}: forced re-reads");
        if after == at {
            hit = Some(i);
            break;
        }
    }
    let i = hit.unwrap_or_else(|| panic!("no job ran exactly at its key's expiry in {TRIES} tries"));
    info!("    a job ran in a pass whose cached time was exactly its key's expiry in try {}", i + 1);
    wait_quiet(&mut [], &mut sh);
}

fn kick_jobs_here(_: usize) -> u64 {
    jobs::kick();
    0
}

/// A job whose notes ran out while it was parked for room goes to a reader instead of using the room it is woken
/// for; the job parked behind it gets that room in the same round (`jobs::kick` goes on past it), not when the first
/// one's read is over. The room here is the log's: core `c`'s admission sees one free sector (test hook), so a
/// multi-key DEL whose record needs two (one of its keys is that long) parks after it has read its keys, one of them
/// alive with an expiry, and a SET of two sectors that waited for a read of its key parks behind it. The expiry
/// passes, the limit is lifted (which wakes nobody) and the queue is kicked exactly once, as by a batch or a flush:
/// the SET runs in that kick and is answered while the DEL's second read is held at the device.
#[test_case]
fn expiry_a_parked_job_whose_notes_ran_out_passes_its_room_on() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let base = time::wall::wall_ms();
    let at = base + HOUR;
    let k = |group: &str| keys_of(c, 1, &format!("exp-kick-{group}")).remove(0);
    let (t, last, u) = (k("t"), k("last"), k("u"));
    // A key of `c` longer than a log sector, which nothing has: with it the DEL's record needs two sectors.
    let h = hasher();
    let long = (0u32..)
        .map(|i| [&i.to_le_bytes()[..], &[b'q'; 6000]].concat())
        .find(|key| shard::owner(h.hash(key), cpu_count()) == c)
        .expect("a long key of the core");
    put_timed(&[(&t, b"timed", at), (&last, b"lasting", base + 1000 * HOUR)]);
    expect(&cmd(&[b"SET", &u, b"uuu"]), OK, "SET");
    flush_to_tables(&[c]);
    // No cache: the reads of `t`, `last` and `u` wait at the device read while the test says so.
    run_on(c, set_cache_on, 0).expect("run_on");
    let reading = || lsm::READ_PAUSED[c].load(Ordering::SeqCst);
    let mut sh = Shared::new();

    // The DEL begins its reads with room in the log.
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    let mut cl = vec![Client::new(del(&[t.clone(), last.clone(), long]))];
    until(&mut cl, &mut sh, "the DEL's first table read", |_| reading());
    // From here admission on `c` sees one free sector: a record of two sectors parks. (Setting the freeze size, to
    // its default here, closes the window an earlier check left open, in which admission does not look at the log.)
    wal::FREE_LIMIT[c].store(1, Ordering::SeqCst);
    freeze_at_all(16 << 20);
    // The DEL's reads see both keys alive; its run finds no room.
    let read = lsm_info(c).stats.blocks_read;
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    until(&mut cl, &mut sh, "the DEL to park", |_| jobs_on(c).parked == 1);
    assert!(lsm_info(c).stats.blocks_read >= read + 2, "the DEL parked before it had read its keys");
    assert!(cl[0].out.is_empty(), "the DEL was answered without room: {:?}", cl[0].out);
    // Behind it: a SET that first waits for a read of its key, and finds no room when that read is done.
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    cl.push(Client::small(cmd(&[b"STRLEN", &u])));
    until(&mut cl, &mut sh, "the STRLEN's table read", |_| reading());
    let waited = jobs_stats(c).waited;
    cl.push(Client::new(cmd(&[b"SET", &u, &[b'w'; 10_000]])));
    until(&mut cl, &mut sh, "the SET to wait for the STRLEN", |_| jobs_stats(c).waited > waited);
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    until(&mut cl, &mut sh, "the SET to park behind the DEL", |cl| jobs_on(c).parked == 2 && one_reply(&cl[1].out));
    assert_eq!(cl[1].out, int(3), "the STRLEN");
    assert!(time::wall::wall_ms() < at, "the expiry passed before the jobs parked");
    let stale = jobs_stats(c).stale_bits;

    advance_to(at);
    // The room is back, and nobody is told: both jobs stay parked.
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    wal::FREE_LIMIT[c].store(0, Ordering::SeqCst);
    drive(&mut cl, &mut sh, 100);
    assert_eq!(jobs_on(c).parked, 2, "a parked job ran without a kick: the test's one kick would prove nothing");
    assert!(cl[0].out.is_empty() && cl[2].out.is_empty(), "a parked job was answered without a kick");

    // One kick: the DEL at the head goes to a reader (held at the device), and the SET behind it runs.
    run_on(c, kick_jobs_here, 0).expect("run_on");
    assert_eq!(jobs_on(c).parked, 0, "the kick stopped at the job whose notes had run out");
    until(&mut cl, &mut sh, "the SET's reply", |cl| cl[2].out.len() >= 5 && (reading() || !cl[0].out.is_empty()));
    assert_eq!(cl[2].out, OK, "the SET parked behind the DEL");
    assert!(cl[0].out.is_empty(), "the DEL ran on notes that had run out: {:?}", cl[0].out);
    assert!(reading(), "the DEL is not at its second read");
    assert_eq!(jobs_stats(c).stale_bits, stale + 1, "forced re-reads");
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    until(&mut cl, &mut sh, "the DEL's reply", |cl| one_reply(&cl[0].out));
    assert_eq!(cl[0].out, int(1), "the parked DEL counted the expired key (or missed the live one)");
    assert_eq!(jobs_stats(c).stale_bits, stale + 1, "forced re-reads");
    drop(cl);
    let mut s = Script::default();
    s.add(&[b"GET", &t], NIL).add(&[b"GET", &last], NIL).add(&[b"STRLEN", &u], &int(10_000));
    s.run("after the DEL");
    wait_quiet(&mut [], &mut sh);
}

// ---------------------------------------------------------------------------------------------------------------------
// Fix round (roadmap 8.2b-ii): an expired value is not copied out of the block cache, the boundary for a one-key
// read and for MGET's reads, a parked job whose notes ran out and whose log failed.

/// Puts the clock exactly at `at` (Unix ms, still ahead), at the start of a millisecond, and core `c`'s cached time
/// with it; that cached time. What `c` runs next runs at `at`, until the real clock ticks.
fn put_clock_exactly_at(c: usize, at: u64) -> u64 {
    let tick = time::wall::wall_ms();
    assert!(tick < at, "the clock is already past {at}");
    while time::wall::wall_ms() == tick {
        core::hint::spin_loop();
    }
    time::wall::advance_for_test(at - time::wall::wall_ms());
    let seen = run_on(c, refresh_here, 0).expect("run_on");
    assert!(seen >= at, "core {c}'s cached time {seen} did not follow the clock to {at}");
    seen
}

/// A value in the block cache that has expired is not copied out of it (`lsm::table_state`: no memory is asked for a
/// reply that is nil), and an MGET's read of it copies and charges nothing (`gather::read`), exactly from the
/// expiry on: `now == expiry` is expired. A live cached value is copied (the counter counts), and a live value read
/// by an MGET is charged (the budget set here is as tight as the reply's block, so any charge refuses the MGET).
///
/// Each read starts after the clock was put exactly at its key's expiry, at the start of a millisecond; a try counts
/// when the owner's cached time is still the expiry after the answer (other tries show "after the expiry" only).
#[test_case]
fn expiry_a_cached_table_value_read_exactly_at_its_expiry_is_not_copied() {
    const TRIES: usize = 32;
    let _s = Session::start();
    let c = (get_cpu_id() + 1) % cpu_count();
    run_on(c, set_cache_on, 1 << 20).expect("run_on");
    let base = time::wall::wall_ms();
    let k = |group: &str, n: usize| keys_of(c, n, &format!("exp-copy-{group}"));
    let (one, many, fill, live) = (k("one", TRIES), k("many", TRIES), k("fill", 63), k("live", 2));
    let none = k("none", 1).remove(0);
    let value = vec![b'c'; 300];
    let expiry = |i: usize| base + (i as u64 + 1) * HOUR;
    let mut items: Vec<(&[u8], &[u8], u64)> = Vec::new();
    items.extend(one.iter().enumerate().map(|(i, key)| (key.as_slice(), &value[..], expiry(i))));
    items.extend(many.iter().enumerate().map(|(i, key)| (key.as_slice(), &value[..], expiry(TRIES + i))));
    items.extend(live.iter().map(|key| (key.as_slice(), &value[..], base + 1000 * HOUR)));
    put_timed(&items);
    expect(&cmd(&[b"SET", &k("sync", 1)[0], b"s"]), OK, "SET");
    flush_to_tables(&[c]);
    let copied = || lsm::CACHE_COPIED[c].load(Ordering::SeqCst);
    // Every block with a timed key is in the cache from here on.
    for chunk in [&one[..], &many[..], &live[..]].concat().chunks(16) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"GET", key], &bulk(&value));
        }
        s.run("before the expiry");
    }
    // A live value comes out of the cache as a copy.
    let (was, s0) = (copied(), lsm_info(c).stats);
    expect(&cmd(&[b"GET", &live[0]]), &bulk(&value), "a live value from the cache");
    let s1 = lsm_info(c).stats;
    assert!(s1.blocks_read == s0.blocks_read && s1.cache_hits > s0.cache_hits, "not from the cache: {s1:?}");
    assert_eq!(copied() - was, value.len() as u64, "a live cached value is copied once");
    let mut sh = Shared::new();

    // One key: GET at the expiry.
    let mut hit = None;
    for (i, key) in one.iter().enumerate() {
        let at = expiry(i);
        let (was, s0) = (copied(), lsm_info(c).stats);
        let before = put_clock_exactly_at(c, at);
        let mut l = Line::new(usize::MAX);
        l.until(&mut sh, &cmd(&[b"GET", key]), "the reply", |l| one_reply(&l.out));
        let after = run_on(c, now_here, 0).expect("run_on");
        let what = &format!("GET, try {i}: run at {before}..={after}, the expiry is {at}");
        l.answers(&mut sh, b"", NIL, what);
        let s1 = lsm_info(c).stats;
        assert!(s1.blocks_read == s0.blocks_read && s1.cache_hits > s0.cache_hits, "{what}: not from the cache");
        assert_eq!(copied(), was, "{what}: an expired value was copied out of the cache");
        if after == at {
            hit = Some(i);
            break;
        }
    }
    let i = hit.unwrap_or_else(|| panic!("no GET ran exactly at its key's expiry in {TRIES} tries"));
    info!("    a GET from the cache ran exactly at its key's expiry in try {}", i + 1);

    // MGET: its budget is exactly the block of a reply of 64 nils (measured: what stays charged while such a reply
    // waits for its client), so a part that charged anything for a value is refused.
    let nils = array((0..64).map(|_| None));
    let mut l = Line::new(0);
    l.until(&mut sh, &mget(&[&fill[..], core::slice::from_ref(&none)].concat()), "the part", |_| {
        gather::charged(c) > 0
    });
    passes(&mut l, &mut sh, 10);
    let block = gather::charged(c);
    l.pipe.tx_cap = 1 << 16;
    l.answers(&mut sh, b"", &nils, "64 keys nothing has");
    no_charge("the measured reply");
    let _cap = Cap::set(c, block);
    let refused = gather::refused(c);
    expect(&mget(&[&fill[..], &live[1..]].concat()), GATHER_OOM, "a live value under the tight budget");
    assert_eq!(gather::refused(c), refused + 1);
    let mut hit = None;
    for (i, key) in many.iter().enumerate() {
        let at = expiry(TRIES + i);
        // The job pauses before its 64th key, the timed one; the clock is put at the expiry; the read follows.
        PACE_HOLD[c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        let keys = [&fill[..], core::slice::from_ref(key)].concat();
        l.until(&mut sh, &mget(&keys), "the pause", |_| PACE_HELD[c].load(Ordering::SeqCst) == 1);
        let was = copied();
        let before = put_clock_exactly_at(c, at);
        PACE_HOLD[c].store(false, Ordering::SeqCst);
        l.until(&mut sh, b"", "the reply", |l| l.out.len() >= nils.len() || l.out.starts_with(b"-"));
        let after = run_on(c, now_here, 0).expect("run_on");
        let what = &format!("MGET, try {i}: read at {before}..={after}, the expiry is {at}");
        l.answers(&mut sh, b"", &nils, what);
        assert_eq!(gather::refused(c), refused + 1, "{what}: the expired value was charged");
        assert_eq!(copied(), was, "{what}: an expired value was copied out of the cache");
        if after == at {
            hit = Some(i);
            break;
        }
    }
    let i = hit.unwrap_or_else(|| panic!("no MGET read ran exactly at its key's expiry in {TRIES} tries"));
    info!("    an MGET's read ran exactly at its key's expiry in try {}", i + 1);
    no_charge("after the reads");
    wait_quiet(&mut [], &mut sh);
}

/// A multi-key job parked for room whose notes ran out, on a core whose log then fails: the run that finds the notes
/// stale meets the failed log first and ends with that error. It does not go back to a reader, and it does not stay
/// parked (the notes are checked where the job runs, `jobs::bits`, so the checks a run begins with still end it).
#[test_case]
fn expiry_a_parked_job_whose_notes_ran_out_ends_with_its_logs_error() {
    let _s = Session::start();
    let c = (get_cpu_id() + 1) % cpu_count();
    let base = time::wall::wall_ms();
    let at = base + HOUR;
    let k = |group: &str| keys_of(c, 1, &format!("exp-fail-{group}")).remove(0);
    let (t, last, small) = (k("t"), k("last"), k("small"));
    // A key of `c` longer than a log sector, which nothing has: with it the DEL's record needs two sectors.
    let h = hasher();
    let long = (0u32..)
        .map(|i| [&i.to_le_bytes()[..], &[b'q'; 6000]].concat())
        .find(|key| shard::owner(h.hash(key), cpu_count()) == c)
        .expect("a long key of the core");
    put_timed(&[(&t, b"timed", at), (&last, b"lasting", base + 1000 * HOUR)]);
    expect(&cmd(&[b"SET", &k("sync"), b"s"]), OK, "SET");
    flush_to_tables(&[c]);
    run_on(c, set_cache_on, 0).expect("run_on");
    let mut sh = Shared::new();
    // The DEL reads its keys with room in the log, then admission sees one free sector (as in the test above): its
    // run parks it.
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    let mut cl = vec![Client::new(del(&[t.clone(), last.clone(), long]))];
    until(&mut cl, &mut sh, "the DEL's first table read", |_| lsm::READ_PAUSED[c].load(Ordering::SeqCst));
    wal::FREE_LIMIT[c].store(1, Ordering::SeqCst);
    freeze_at_all(16 << 20);
    let read = lsm_info(c).stats.blocks_read;
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    until(&mut cl, &mut sh, "the DEL to park", |_| jobs_on(c).parked == 1);
    assert!(lsm_info(c).stats.blocks_read >= read + 2, "the DEL parked before it had read its keys");
    assert!(time::wall::wall_ms() < at, "the expiry passed before the job parked");
    let stale = jobs_stats(c).stale_bits;
    advance_to(at);
    // A small write waits in a batch the committer does not write yet; that batch's write then fails.
    wal::HOLD[c].store(true, Ordering::SeqCst);
    let logged = info(c).appended;
    cl.push(Client::small(cmd(&[b"SET", &small, b"s"])));
    until(&mut cl, &mut sh, "the small write in the log", |_| info(c).appended > logged);
    assert!(cl[0].out.is_empty() && jobs_on(c).parked == 1, "the DEL ran without room: {:?}", cl[0].out);
    let read = lsm_info(c).stats.blocks_read;
    fail_log(c);
    until(&mut cl, &mut sh, "the errors", |cl| one_reply(&cl[0].out) && one_reply(&cl[1].out));
    assert_eq!(cl[0].out, IO, "the parked DEL");
    assert_eq!(cl[1].out, IO, "the small write");
    assert_eq!(jobs_stats(c).stale_bits, stale + 1, "the notes did not run out");
    assert_eq!(lsm_info(c).stats.blocks_read, read, "the DEL read again instead of ending with the error");
    assert_eq!(jobs_on(c).parked, 0, "a job is still parked");
    wait_quiet(&mut cl, &mut sh);
}
