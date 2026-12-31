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
//!
//! The third part (roadmap 8.2b-iii, "Drops") is about flushes and compactions: they turn an expired value into a
//! tombstone under ADR 0013's rule (expired by the owner's cached time, no memtable entry for the key, no FLUSHALL
//! waiting for its table removal), and keep it otherwise. What a wrong drop loses shows after a "reboot" of the
//! owner: a record still in the log that builds on the value (a PERSIST, an APPEND) is replayed without its base.
//! No command changes an expiry before roadmap 8.3, so the PERSISTs go through the store as the timed SETs do.
//!
//! The fourth part (roadmap 8.2b-iv, "Cleanup by expiry") is about what makes a cleanup worth it on a full core: the
//! entries of a table above the bottom level count as deletes once all of them have expired by the owner's cached
//! time, and a table a shadow-mode cleanup already ran against counts nothing, whenever its entries expire (`lsm`
//! compaction docs, "Baseline"). A test that expects no cleanup shows that the compactor did look
//! (`lsm::COMPACT_RUNS`).
//!
//! The fifth part (roadmap 8.2b-v, "Compactor timer") is about a full core on which nothing happens: the compactor
//! holds a timer for the next expiry that can make a cleanup worth it, and looks when it passed. The tests move
//! the clock to a little before the expiry, wake the compactor (and nothing else) so that it arms again, check that
//! it is armed for the expiry with the clock still before it (else they start over with more room), and then wait
//! for real.

use alloc::{boxed::Box, format, vec, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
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
    lsm::{
        DISK_FULL, SMALL, flush_all, freeze_at_all, freeze_now_here, hold_compactions, kick_compactor,
        kick_flusher_here, lsm_info, set_cache_on, value, wait_for, wake_compactor,
    },
    mget::{Cap, GATHER_OOM, Line, array, expect, mget, no_charge, passes},
    mset::msetnx,
    serve, setup,
    wal::{Client, Session, drive, info, jobs_stats, kick_here, recover},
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

// ---------------------------------------------------------------------------------------------------------------------
// Drops (roadmap 8.2b-iii): what flushes and compactions do with expired values

/// A PERSIST for [`persist_here`]: `table` is what the tables hold for the key (its value and expiry) when no
/// memtable has it, and `len` the value's length (it is copied up into the active store).
struct Persist<'a> {
    key: &'a [u8],
    table: Option<(&'a [u8], u64)>,
    len: usize,
}

/// On the key's owner, with the log on: PERSIST of a live key, as `kv::run` does a write once the table read (if
/// one was needed) is in: the value goes into the active store without an expiry, the log gets the relative `Expire`
/// record alone.
fn persist_here(arg: usize) -> u64 {
    use kvstore::redo::{EXPIRY_BYTES, KEY_RECORD_OVERHEAD};
    // SAFETY: `arg` is the caller's `Persist`, alive until the call returns.
    let p = unsafe { &*(arg as *const Persist<'_>) };
    let now = reactor::now_ms();
    let hash = hasher().hash(p.key);
    let bound = KEY_RECORD_OVERHEAD + EXPIRY_BYTES + p.key.len();
    let grow = kvstore::entry_cost(p.key.len(), p.len + kvstore::value::HEADER);
    assert!(matches!(lsm::admit(grow, bound, lsm::WriteKind::Adds), Ok(())), "kv: no room for the PERSIST");
    assert!(matches!(wal::reserve(bound), Ok(())), "kv: no room in the log for the PERSIST");
    let state = p.table.map(|(data, expiry)| TableState::Value { data, expiry });
    let known: &dyn Known = match &state {
        Some(s) => s,
        None => &exec::NoTables,
    };
    let done = with_store(|m| {
        wal::with_log(|log, scratch| {
            let args = exec::Args::Key { hash, key: p.key, value: &[], n: 0, expiry: 0 };
            matches!(
                exec::execute(m, Some(log), Op::Expire, args, known, now, scratch),
                exec::Exec::Done(exec::Outcome::Int(1))
            )
        })
    })
    .flatten();
    assert_eq!(done, Some(true), "kv: the PERSIST found no live key");
    1
}

/// PERSIST of `key`, whose value of `len` bytes is in a memtable (`table`: `None`) or only in the tables (what they
/// hold). Not durable until a command through a connection to the owner follows it.
fn persist(key: &[u8], table: Option<(&[u8], u64)>, len: usize) {
    let p = Persist { key, table, len };
    assert_eq!(on_owner(owner_of(key), persist_here, &p as *const Persist<'_> as usize), 1);
}

/// Freezes core `c`'s active store (it has entries).
fn freeze(c: usize) {
    assert_eq!(run_on(c, freeze_now_here, 0).expect("run_on"), 1, "core {c} had nothing to freeze");
}

/// One forced compaction on core `c`, to its commit (the tests hold compactions otherwise): the state after it.
fn force_compaction(c: usize) -> lsm::LsmInfo {
    let before = lsm_info(c).stats;
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, true);
    let i = wait_for(c, "the forced compaction", |i| i.stats.compactions > before.compactions && !i.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    assert_eq!(i.stats.compactions, before.compactions + 1, "core {c}: {i:?}");
    assert_eq!(i.stats.compactions_stale, before.compactions_stale, "core {c}: a compaction was abandoned: {i:?}");
    assert!(!i.broken && !i.disk_full, "core {c}: {i:?}");
    i
}

/// Begins a forced compaction on core `c` and leaves it paused right after its begin, before its first step.
fn pause_in_a_compaction(c: usize) {
    lsm::COMPACT_PAUSE[c].store(true, Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, true);
    until(&mut [], &mut Shared::new(), "a compaction to begin", |_| lsm::COMPACT_PAUSED[c].load(Ordering::SeqCst));
    // None begins after this one.
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
}

/// "Reboots" every core in `owners`: the log replayed over the tables.
fn restart(owners: &[usize]) {
    for &o in owners {
        recover(o);
    }
}

/// The four counters of the drops: `(flush_expired, compact_expired, expiry_kept, expiry_held)`.
fn drops(s: &lsm::LsmStats) -> (u64, u64, u64, u64) {
    (s.flush_expired, s.compact_expired, s.expiry_kept, s.expiry_held)
}

/// `drops` of `after` less those of `before`.
fn drops_since(before: &lsm::LsmStats, after: &lsm::LsmStats) -> (u64, u64, u64, u64) {
    let (a, b) = (drops(after), drops(before));
    (a.0 - b.0, a.1 - b.1, a.2 - b.2, a.3 - b.3)
}

/// A flush writes a value that has expired, with no newer entry for its key, as a tombstone: counted, a tombstone in
/// the table (not the value, and not nothing: the older copy in an older table stays hidden, also after a restart,
/// when only the tables answer). A value whose expiry is still ahead goes in as it is, with its expiry.
#[test_case]
fn expiry_a_flush_writes_an_expired_value_as_a_tombstone() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    let base = time::wall::wall_ms();
    let (at, later) = (base + HOUR, base + 2 * HOUR);
    let k = owners.map(|o| keys_of(o, 3, "exp-flush"));
    let live = owners.map(|o| keys_of(o, 1, "exp-flush-live").remove(0));
    let plain = owners.map(|o| keys_of(o, 1, "exp-flush-plain").remove(0));
    // The older copies, without an expiry, in a table of their own.
    let mut s = Script::default();
    for key in k.iter().flatten() {
        s.add(&[b"SET", key, b"old"], OK);
    }
    s.run("SET");
    flush_to_tables(&owners);
    for n in 0..2 {
        put_timed(&[(&k[n][0], b"new", at), (&k[n][1], b"new", at), (&k[n][2], b"new", at), (&live[n], b"l", later)]);
        expect(&cmd(&[b"SET", &plain[n], b"plain"]), OK, "SET");
    }
    let before = owners.map(lsm_info);
    advance_to(at);
    flush_to_tables(&owners);
    for (n, (&o, b)) in owners.iter().zip(&before).enumerate() {
        let i = lsm_info(o);
        assert_eq!(i.stats.flushes, b.stats.flushes + 1, "core {o}: {i:?}");
        assert_eq!(drops_since(&b.stats, &i.stats), (3, 0, 0, 0), "core {o}: {i:?}");
        // The older table's three values, and in the new one three tombstones and the two other values.
        assert_eq!((i.tables, i.entries, i.tombstones), (2, 8, 3), "core {o}: {i:?}");
        // The bytes counted are those written: three keys alone (tombstones), two keys with their values.
        let keys: usize = k[n].iter().map(Vec::len).sum();
        let two = ::lsm::Lookup::Value { data: b"l", expiry: later }.stored_len()
            + ::lsm::Lookup::Value { data: b"plain", expiry: 0 }.stored_len();
        let written = (keys + live[n].len() + plain[n].len() + two) as u64;
        assert_eq!(i.stats.flushed_bytes - b.stats.flushed_bytes, written, "core {o}: bytes of what was written");
    }
    let check = |what: &str| {
        let mut s = Script::default();
        for n in 0..2 {
            for key in &k[n] {
                s.add(&[b"GET", key], NIL);
            }
            s.add(&[b"GET", &live[n]], &bulk(b"l")).add(&[b"GET", &plain[n]], &bulk(b"plain"));
        }
        s.run(what);
    };
    check("after the flush");
    restart(&owners);
    for &o in &owners {
        let i = lsm_info(o);
        assert_eq!((i.tables, i.entries, i.tombstones, i.frozen), (2, 8, 3, 0), "core {o}, restarted: {i:?}");
        assert_eq!(run_on(o, in_memory_here, 0), Ok(0), "core {o}: the restart replayed something");
    }
    check("after the restart, from the tables alone");
    // The value that was not yet expired went into the table with its expiry.
    advance_to(later);
    expect(&[cmd(&[b"GET", &live[0]]), cmd(&[b"GET", &live[1]])].concat(), &NIL.repeat(2), "after the later expiry");
    wait_quiet(&mut [], &mut Shared::new());
}

/// A flush keeps an expired value as it is while a newer memtable has an entry for its key, whatever that entry is:
/// a PERSIST's or an APPEND's (their log records are relative to the value being flushed), in the active store or
/// in a newer frozen one, a tombstone, or a value that has itself expired. After the flush the owner "reboots" with
/// those records still in its log: replayed over the table, the persisted keys are alive with their values and the
/// appended one is gone with its expiry (replayed over a tombstone, the PERSISTs find no key and the APPEND makes a
/// new value that never expires). A key without a newer entry is dropped by the same flush.
#[test_case]
fn expiry_a_flush_keeps_an_expired_value_that_a_newer_memtable_entry_builds_on() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    for &o in &owners {
        let what = &format!("core {o}");
        let at = time::wall::wall_ms() + HOUR;
        let k = |group: &str| keys_of(o, 1, &format!("exp-keep-{group}")).remove(0);
        // PERSIST in the active store and in a newer frozen one, APPEND, DEL, nothing newer.
        let (kp, kf, ka, kd, kx) = (k("persist"), k("frozen"), k("append"), k("del"), k("none"));
        lsm::FLUSH_HOLD[o].store(true, Ordering::SeqCst);
        let timed: Vec<(&[u8], &[u8], u64)> =
            [&kp, &kf, &ka, &kd, &kx].iter().map(|key| (key.as_slice(), &b"val"[..], at)).collect();
        put_timed(&timed);
        expect(&cmd(&[b"SET", &k("plain"), b"plain"]), OK, "SET");
        // The store to flush, then a second frozen store that holds one PERSIST, then the active one's entries.
        freeze(o);
        persist(&kf, None, 3);
        expect(&cmd(&[b"SET", &k("sync"), b"s"]), OK, "SET");
        freeze(o);
        persist(&kp, None, 3);
        let mut s = Script::default();
        s.add(&[b"APPEND", &ka, b"+x"], &int(5)).add(&[b"DEL", &kd], &int(1));
        s.run(what);
        let before = lsm_info(o);
        assert_eq!((before.frozen, before.tables), (2, 0), "{what}: {before:?}");
        advance_to(at);
        // The first store's flush alone: held before its commit while the hold on the next flush is set again.
        lsm::COMMIT_HOLD[o].store(true, Ordering::SeqCst);
        lsm::FLUSH_HOLD[o].store(false, Ordering::SeqCst);
        run_on(o, kick_flusher_here, 0).expect("run_on");
        until(&mut [], &mut Shared::new(), "the flush to reach its commit", |_| {
            lsm::COMMIT_WAITING[o].load(Ordering::SeqCst)
        });
        lsm::FLUSH_HOLD[o].store(true, Ordering::SeqCst);
        lsm::COMMIT_HOLD[o].store(false, Ordering::SeqCst);
        let i = wait_for(o, "the first store's flush", |i| i.stats.flushes > before.stats.flushes && !i.flushing);
        // It completed, and kept four of the five expired values.
        assert_eq!((i.stats.flushes, i.frozen, i.tables), (before.stats.flushes + 1, 1, 1), "{what}: {i:?}");
        assert_eq!(i.stats.flushes_dropped, before.stats.flushes_dropped, "{what}: {i:?}");
        assert_eq!(i.stats.flush_restarts, before.stats.flush_restarts, "{what}: the counts below are per pass");
        assert_eq!(drops_since(&before.stats, &i.stats), (1, 0, 4, 0), "{what}: {i:?}");
        assert_eq!((i.entries, i.tombstones), (6, 1), "{what}: {i:?}");
        let mut check = Script::default();
        check.add(&[b"GET", &kp], &bulk(b"val")).add(&[b"GET", &kf], &bulk(b"val"));
        check.add(&[b"GET", &ka], NIL).add(&[b"GET", &kd], NIL).add(&[b"GET", &kx], NIL);
        check.add(&[b"GET", &k("plain")], &bulk(b"plain"));
        check.run(&format!("{what}, after the flush"));
        // The records after the flush's checkpoint are replayed over its table.
        let replayed = recover(o);
        assert!(replayed >= 5, "{what}: {replayed} records replayed, five came after the flushed store");
        let i = lsm_info(o);
        assert_eq!((i.tables, i.entries, i.tombstones), (1, 6, 1), "{what}, restarted: {i:?}");
        check.run(&format!("{what}, after the restart"));
        lsm::FLUSH_HOLD[o].store(false, Ordering::SeqCst);
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// A flush judges each expired entry once, though its add is tried again after the pages the entry before it staged
/// are written: every value here is larger than a page, so every add but the first meets staged pages. Exactly the
/// values with a newer entry are counted as kept and exactly the others as dropped, and the bytes counted are those
/// written.
#[test_case]
fn expiry_a_flush_judges_each_entry_once_across_its_retries() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let big = vec![b'b'; 5000];
    for o in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {o}");
        let at = time::wall::wall_ms() + HOUR;
        let mut k = keys_of(o, 30, "exp-once");
        // In the order the flush adds them: plain, expired and kept, expired and dropped, in turns.
        k.sort();
        lsm::FLUSH_HOLD[o].store(true, Ordering::SeqCst);
        let mut plain = Script::default();
        let mut dels = Script::default();
        let mut written = 0;
        for (i, key) in k.iter().enumerate() {
            let stored = |expiry| ::lsm::Lookup::Value { data: &big, expiry }.stored_len();
            match i % 3 {
                0 => {
                    plain.add(&[b"SET", key, &big], OK);
                    written += key.len() + stored(0);
                }
                1 => {
                    put_timed(&[(key, &big, at)]);
                    dels.add(&[b"DEL", key], &int(1));
                    written += key.len() + stored(at);
                }
                _ => {
                    put_timed(&[(key, &big, at)]);
                    written += key.len();
                }
            }
        }
        plain.run(what);
        freeze(o);
        // Tombstones in the active store for every second timed key.
        dels.run(what);
        let before = lsm_info(o);
        let retries = lsm::FLUSH_PENDING[o].load(Ordering::SeqCst);
        advance_to(at);
        lsm::FLUSH_HOLD[o].store(false, Ordering::SeqCst);
        run_on(o, kick_flusher_here, 0).expect("run_on");
        let i = wait_for(o, "the flush", |i| i.stats.flushes > before.stats.flushes && i.frozen == 0);
        assert_eq!(i.stats.flushes, before.stats.flushes + 1, "{what}: {i:?}");
        assert_eq!(i.stats.flush_restarts, before.stats.flush_restarts, "{what}: the counts below are per pass");
        assert_eq!(drops_since(&before.stats, &i.stats), (10, 0, 10, 0), "{what}: {i:?}");
        assert_eq!((i.tables, i.entries, i.tombstones), (1, 30, 10), "{what}: {i:?}");
        assert_eq!(i.stats.flushed_bytes - before.stats.flushed_bytes, written as u64, "{what}: bytes written");
        // 20 values of more than a page each.
        assert!(i.stats.table_pages - before.stats.table_pages >= 40, "{what}: {i:?}");
        // Each of them staged pages that the add of the entry after it met: every expired value's add (the kept ones
        // follow a plain value, the dropped ones a kept one) was tried again at least once.
        let retries = lsm::FLUSH_PENDING[o].load(Ordering::SeqCst) - retries;
        assert!(retries >= 20, "{what}: {retries} adds were tried again: the test shows nothing");
        let mut s = Script::default();
        for (i, key) in k.iter().enumerate() {
            s.add(&[b"GET", key], &if i % 3 == 0 { bulk(&big) } else { NIL.to_vec() });
        }
        s.run(what);
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// A compaction drops expired table values that no memtable has an entry for: counted, gone from the outputs, and
/// absent to every read, also after a restart. The older copies in the level below were merged in the same
/// compaction: they went as shadowed and do not come back for the newer one having expired. Before the expiry the
/// same values are there.
#[test_case]
fn expiry_a_compaction_drops_expired_table_values_without_a_memtable_entry() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    let base = time::wall::wall_ms();
    let (at, later) = (base + HOUR, base + 1000 * HOUR);
    let k = owners.map(|o| keys_of(o, 4, "exp-compact"));
    let live = owners.map(|o| keys_of(o, 1, "exp-compact-live").remove(0));
    let plain = owners.map(|o| keys_of(o, 1, "exp-compact-plain").remove(0));
    // The older copies, moved below L0.
    let mut s = Script::default();
    for key in k.iter().flatten() {
        s.add(&[b"SET", key, b"old"], OK);
    }
    s.run("SET");
    flush_to_tables(&owners);
    for &o in &owners {
        let i = force_compaction(o);
        assert!(i.l0 == 0 && i.levels_pages > 0 && i.entries == 4, "core {o}: nothing below L0: {i:?}");
    }
    for n in 0..2 {
        let timed: Vec<(&[u8], &[u8], u64)> = k[n].iter().map(|key| (key.as_slice(), &b"new"[..], at)).collect();
        put_timed(&timed);
        put_timed(&[(&live[n], b"l", later)]);
        expect(&cmd(&[b"SET", &plain[n], b"plain"]), OK, "SET");
    }
    flush_to_tables(&owners);
    let mut s = Script::default();
    for key in k.iter().flatten() {
        s.add(&[b"GET", key], &bulk(b"new"));
    }
    s.run("before the expiry");
    advance_to(at);
    for &o in &owners {
        let before = lsm_info(o);
        assert_eq!((before.l0, before.entries), (1, 10), "core {o}: {before:?}");
        let i = force_compaction(o);
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 4, 0, 0), "core {o}: {i:?}");
        // What is left: the value with the later expiry and the plain one.
        assert_eq!((i.l0, i.entries, i.tombstones), (0, 2, 0), "core {o}: {i:?}");
        assert_eq!(i.stats.flushes, before.stats.flushes, "core {o}: a flush ran: {i:?}");
    }
    let check = |what: &str| {
        let mut s = Script::default();
        for n in 0..2 {
            for key in &k[n] {
                s.add(&[b"GET", key], NIL).add(&[b"EXISTS", key], &int(0));
            }
            s.add(&[b"GET", &live[n]], &bulk(b"l")).add(&[b"GET", &plain[n]], &bulk(b"plain"));
        }
        s.add(&[b"DBSIZE"], &int(4));
        s.run(what);
    };
    check("after the compaction");
    restart(&owners);
    for &o in &owners {
        let i = lsm_info(o);
        assert_eq!((i.entries, i.tombstones), (2, 0), "core {o}, restarted: {i:?}");
    }
    check("after the restart");
    wait_quiet(&mut [], &mut Shared::new());
}

/// The case ADR 0013 rejects "dropping whatever is expired" for: a value with an expiry lives in a table, a PERSIST
/// (or an APPEND) of it is in the memtable and in the log only, the old expiry passes, a compaction rewrites the
/// table, and the core restarts before any flush. The compaction must keep the table's copy (a memtable has an
/// entry for the key): replayed over it, the persisted key is alive with its value and the appended one is gone with
/// its expiry. Replayed over nothing, the PERSIST finds no key (an acknowledged key lost) and the APPEND makes a
/// value that never expires. A key with a tombstone in the memtable is kept as well; one without an entry is dropped
/// by the same compaction.
///
/// With `reboot_first` the cores restart once more before the compaction: the entries the rule looks for are then
/// the ones the boot replayed from the log (the rule needs nothing persisted), the APPEND's among them replayed over
/// a base that had expired by then.
fn compaction_keeps_what_a_memtable_entry_builds_on(reboot_first: bool) {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let owners = [me, (me + 1) % cpu_count()];
    let at = time::wall::wall_ms() + HOUR;
    let keys = owners.map(|o| {
        let k = |group: &str| keys_of(o, 1, &format!("exp-rejected-{group}")).remove(0);
        [k("persist"), k("append"), k("del"), k("none"), k("plain")]
    });
    for k in &keys {
        let timed: Vec<(&[u8], &[u8], u64)> = k[..4].iter().map(|key| (key.as_slice(), &b"val"[..], at)).collect();
        put_timed(&timed);
        expect(&cmd(&[b"SET", &k[4], b"plain"]), OK, "SET");
    }
    flush_to_tables(&owners);
    // In the memtable and the log only. The APPEND and the DEL read the table; their replies make the PERSIST's
    // record durable too.
    for k in &keys {
        persist(&k[0], Some((b"val", at)), 3);
        let mut s = Script::default();
        s.add(&[b"APPEND", &k[1], b"+x"], &int(5)).add(&[b"DEL", &k[2]], &int(1));
        s.run("before the expiry");
    }
    advance_to(at);
    let check = |what: &str| {
        for k in &keys {
            let mut s = Script::default();
            s.add(&[b"GET", &k[0]], &bulk(b"val")).add(&[b"GET", &k[1]], NIL).add(&[b"GET", &k[2]], NIL);
            s.add(&[b"GET", &k[3]], NIL).add(&[b"GET", &k[4]], &bulk(b"plain"));
            s.run(what);
        }
    };
    if reboot_first {
        for &o in &owners {
            let replayed = recover(o);
            assert!(replayed >= 3, "core {o}: {replayed} records replayed, the test wrote 3 after the flush");
        }
        check("after the restart before the compaction");
    }
    for &o in &owners {
        let before = lsm_info(o);
        // The one table as the flush left it: nothing was flushed or compacted since.
        assert_eq!((before.l0, before.entries, before.frozen), (1, 5, 0), "core {o}: {before:?}");
        assert_eq!(run_on(o, in_memory_here, 0), Ok(3), "core {o}: the three writes are not in its active store");
        let i = force_compaction(o);
        // The compaction ran to its commit and kept three of the four expired values.
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 1, 3, 0), "core {o}: {i:?}");
        assert_eq!((i.l0, i.entries, i.tombstones), (0, 4, 0), "core {o}: {i:?}");
        // No flush: the three writes are still in memory and in the log alone.
        assert_eq!((i.stats.flushes, i.frozen), (before.stats.flushes, 0), "core {o}: a flush ran: {i:?}");
        assert_eq!(run_on(o, in_memory_here, 0), Ok(3), "core {o}");
    }
    check("after the compaction");
    for &o in &owners {
        let replayed = recover(o);
        assert!(replayed >= 3, "core {o}: {replayed} records replayed, the test wrote 3 after the flush");
        let i = lsm_info(o);
        assert_eq!((i.entries, i.frozen), (4, 0), "core {o}, restarted: {i:?}");
    }
    check("after the restart");
    wait_quiet(&mut [], &mut Shared::new());
}

#[test_case]
fn expiry_a_compaction_keeps_an_expired_table_value_that_a_memtable_entry_builds_on() {
    compaction_keeps_what_a_memtable_entry_builds_on(false);
}

#[test_case]
fn expiry_a_compaction_after_a_restart_keeps_what_the_replayed_records_build_on() {
    compaction_keeps_what_a_memtable_entry_builds_on(true);
}

/// A FLUSHALL whose record is not durable yet (its log is held) while a compaction that began before it is still
/// merging: the FLUSHALL emptied the memtables, so no entry stands for the PERSIST and the APPEND before it any
/// more, yet a crash now replays them. The compaction is small enough never to yield, so it does not see that it is
/// stale and commits: it must drop nothing while the removal waits. Then the log fails (the client gets the error,
/// the tables stay) and the cores restart: the persisted key is alive, the appended one is gone with its expiry.
#[test_case]
fn expiry_a_compaction_drops_nothing_while_a_flushall_waits_for_its_record() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {c}");
        let at = time::wall::wall_ms() + HOUR;
        let k = |group: &str| keys_of(c, 1, &format!("exp-held-{group}")).remove(0);
        let (kp, ka, kx, plain) = (k("persist"), k("append"), k("none"), k("plain"));
        put_timed(&[(&kp, b"val", at), (&ka, b"val", at), (&kx, b"val", at)]);
        expect(&cmd(&[b"SET", &plain, b"plain"]), OK, "SET");
        flush_to_tables(&[c]);
        persist(&kp, Some((b"val", at)), 3);
        expect(&cmd(&[b"APPEND", &ka, b"+x"]), &int(5), what);
        advance_to(at);
        pause_in_a_compaction(c);
        // The FLUSHALL runs on the core and waits for its record.
        wal::HOLD[c].store(true, Ordering::SeqCst);
        let mut sh = Shared::new();
        let mut cl = vec![Client::small(cmd(&[b"FLUSHALL"]))];
        until(&mut cl, &mut sh, "the FLUSHALL to run", |_| info(c).pending_records > 0 && lsm_info(c).drop_tables);
        let before = lsm_info(c);
        assert!(before.compacting && before.tables == 1 && before.entries == 4, "{what}: {before:?}");
        assert_eq!(run_on(c, in_memory_here, 0), Ok(0), "{what}: the FLUSHALL left memtable entries");
        lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
        until(&mut cl, &mut sh, "the compaction's commit", |_| {
            let i = lsm_info(c);
            i.stats.compactions > before.stats.compactions && !i.compacting
        });
        let i = lsm_info(c);
        // It committed (not abandoned as stale), with every expired value held.
        assert_eq!(i.stats.compactions, before.stats.compactions + 1, "{what}: {i:?}");
        assert_eq!(i.stats.compactions_stale, before.stats.compactions_stale, "{what}: {i:?}");
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 0, 3), "{what}: {i:?}");
        assert!(i.drop_tables && i.tables == 1 && i.entries == 4 && i.l0 == 0, "{what}: {i:?}");
        assert!(cl[0].out.is_empty(), "{what}: answered before its record was durable: {:?}", cl[0].out);
        // The "crash" before the FLUSHALL is durable: its batch fails, the tables stay, the cores restart.
        fail_log(c);
        until(&mut cl, &mut sh, "the FLUSHALL's error", |cl| one_reply(&cl[0].out));
        assert_eq!(cl[0].out, IO, "{what}");
        drop(cl);
        restart(&(0..cpu_count()).collect::<Vec<_>>());
        let i = lsm_info(c);
        assert!(i.tables == 1 && i.entries == 4 && !i.drop_tables, "{what}, restarted: {i:?}");
        let mut s = Script::default();
        s.add(&[b"GET", &kp], &bulk(b"val")).add(&[b"GET", &ka], NIL).add(&[b"GET", &kx], NIL);
        s.add(&[b"GET", &plain], &bulk(b"plain"));
        s.run(&format!("{what}, after the restart"));
        wait_quiet(&mut [], &mut sh);
    }
}

/// A second FLUSHALL while the first one's table removal still waits (it finds nothing older, so it asks for no
/// removal of its own) leaves the removal pending: a compaction paused before the first and released after the
/// second still drops nothing, and commits. The removal then takes its outputs too.
#[test_case]
fn expiry_a_second_flushall_keeps_a_paused_compaction_held() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {c}");
        let at = time::wall::wall_ms() + HOUR;
        let k = keys_of(c, 3, "exp-twice");
        put_timed(&[(&k[0], b"val", at), (&k[1], b"val", at), (&k[2], b"val", at)]);
        expect(&cmd(&[b"SET", &keys_of(c, 1, "exp-twice-plain").remove(0), b"plain"]), OK, "SET");
        flush_to_tables(&[c]);
        advance_to(at);
        pause_in_a_compaction(c);
        lsm::DROP_HOLD[c].store(true, Ordering::SeqCst);
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        let first = lsm_info(c);
        assert!(first.drop_tables && first.tables == 1 && first.compacting, "{what}: {first:?}");
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        let before = lsm_info(c);
        assert!(before.drop_tables && before.tables == 1 && before.compacting, "{what}: {before:?}");
        lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
        let i =
            wait_for(c, "the compaction's commit", |i| i.stats.compactions > before.stats.compactions && !i.compacting);
        assert_eq!(i.stats.compactions_stale, before.stats.compactions_stale, "{what}: {i:?}");
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 0, 3), "{what}: {i:?}");
        assert!(i.drop_tables && i.tables == 1 && i.entries == 4, "{what}: {i:?}");
        lsm::DROP_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        let i = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables);
        assert!(!i.broken && i.stats.removals > before.stats.removals, "{what}: {i:?}");
        expect(&[cmd(&[b"GET", &k[0]]), cmd(&[b"DBSIZE"])].concat(), &[NIL, &int(0)[..]].concat(), what);
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// A flush that runs while a FLUSHALL's table removal waits drops nothing (a defence: only the tests' freeze hook
/// freezes a store then). Its store came after the FLUSHALL and nothing newer has its keys, so only the pending
/// removal keeps its expired values; the flush itself completes. The removal then takes its table too.
#[test_case]
fn expiry_a_flush_drops_nothing_while_a_flushall_waits_for_its_table_removal() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {c}");
        let at = time::wall::wall_ms() + HOUR;
        let k = keys_of(c, 4, "exp-removal");
        expect(&cmd(&[b"SET", &k[3], b"old"]), OK, "SET");
        flush_to_tables(&[c]);
        lsm::DROP_HOLD[c].store(true, Ordering::SeqCst);
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        put_timed(&[(&k[0], b"val", at), (&k[1], b"val", at), (&k[2], b"val", at)]);
        expect(&cmd(&[b"SET", &k[3], b"plain"]), OK, "SET");
        advance_to(at);
        let before = lsm_info(c);
        assert!(before.drop_tables && before.tables == 1 && before.frozen == 0, "{what}: {before:?}");
        freeze(c);
        let i = wait_for(c, "the flush", |i| i.stats.flushes > before.stats.flushes && i.frozen == 0);
        assert_eq!(i.stats.flushes, before.stats.flushes + 1, "{what}: {i:?}");
        assert_eq!(i.stats.flushes_dropped, before.stats.flushes_dropped, "{what}: the flush was abandoned: {i:?}");
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 0, 3), "{what}: {i:?}");
        assert!(i.drop_tables && i.tables == 2 && i.tombstones == 0, "{what}: {i:?}");
        lsm::DROP_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        let i = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables);
        assert!(!i.broken, "{what}: {i:?}");
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// On this core, whose flusher has a frozen store to flush: passes until the flush has begun, which leaves the flusher
/// at its first wait after its begin (nothing of this core runs between two passes); then this core's part of a
/// FLUSHALL, as its command runs it, before the next pass. So the FLUSHALL lands inside the flush by construction,
/// not by winning a race against it. Its record is made durable (the removal and the replies wait for it).
fn flushall_at_the_first_wait_of_the_flush(me: usize) {
    assert_eq!(me, get_cpu_id());
    // A flush that finished its table in its first run would say so here instead of going on to its commit.
    lsm::COMMIT_HOLD[me].store(true, Ordering::SeqCst);
    let deadline = time::now() + Duration::from_secs(20);
    while !lsm::inspect().is_some_and(|i| i.flushing) {
        assert!(time::now() < deadline, "the flush never began: {:?}", lsm_info(me));
        reactor::block_on(YieldNow(false));
    }
    assert!(!lsm::COMMIT_WAITING[me].load(Ordering::SeqCst), "the flush is past its finish: no wait inside it");
    let ran = reactor::block_on(async { execute(Op::FlushAll, Args::None) });
    assert!(matches!(ran, Ran::Done(Outcome::Ok)), "the FLUSHALL did not run: {ran:?}");
    assert_eq!(in_memory_here(0), 0, "the FLUSHALL left the store of the flush in the memtables");
    assert!(!lsm::COMMIT_WAITING[me].load(Ordering::SeqCst), "the flush went on during the FLUSHALL");
    lsm::COMMIT_HOLD[me].store(false, Ordering::SeqCst);
    run_on(me, kick_here, 0).expect("run_on");
}

/// A FLUSHALL in the middle of a flush whose store holds expired values: the flush is abandoned (its store was
/// dropped; whatever it judged after the FLUSHALL it kept), and an abandoned flush counts no dropped values. Nothing
/// comes back, also after a restart.
#[test_case]
fn expiry_a_flush_that_a_flushall_drops_counts_no_expired_values() {
    let _s = Session::start();
    hold_compactions();
    freeze_at_all(8 << 20);
    let me = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let k = keys_of(me, 3000, "exp-mid");
    // A third of the keys expire; the others keep the flush busy writing pages.
    let mut plain = Vec::new();
    for (i, key) in k.iter().enumerate() {
        if i % 3 == 0 {
            put_timed(&[(key, b"val", at)]);
        } else {
            plain.extend(cmd(&[b"SET", key, &value(key, 0)]));
        }
        if plain.len() >= 32 << 10 || i + 1 == k.len() {
            let n = plain.windows(5).filter(|w| w == b"\r\nSET").count();
            expect(&plain, &OK.repeat(n), "SET");
            plain.clear();
        }
    }
    advance_to(at);
    let before = lsm_info(me);
    assert_eq!((before.frozen, before.tables), (0, 0), "{before:?}");
    freeze(me);
    flushall_at_the_first_wait_of_the_flush(me);
    let i = wait_for(me, "the FLUSHALL's end", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables && !i.flushing);
    assert_eq!(i.stats.flushes_dropped, before.stats.flushes_dropped + 1, "the flush was not abandoned: {i:?}");
    assert_eq!(i.stats.flushes, before.stats.flushes, "{i:?}");
    // What it judged between the FLUSHALL and its next look at its generation it held: never "kept", which is the
    // answer of the stores' rule. (How many depends on where its first wait was;
    // `expiry_a_flush_holds_what_it_judges_after_a_flushall_dropped_its_store` has the exact count.)
    let (flushed, compacted, kept, held) = drops_since(&before.stats, &i.stats);
    assert_eq!((flushed, compacted, kept), (0, 0, 0), "an abandoned flush counted drops: {i:?}");
    assert!(held > 0, "the flush judged nothing after the FLUSHALL: {i:?}");
    info!("    the flush judged {held} expired values after the FLUSHALL");
    let gone = |what: &str| {
        let mut s = Script::default();
        for key in k.iter().step_by(97) {
            s.add(&[b"GET", key], NIL);
        }
        s.add(&[b"DBSIZE"], &int(0));
        s.run(what);
    };
    gone("after the FLUSHALL");
    restart(&[me]);
    gone("after the restart");
    wait_quiet(&mut [], &mut Shared::new());
}

/// A cleanup (the compaction of a full core: the bottom level rewritten against the tables above it), in its merge
/// mode and in its shadow mode, follows the same rule at each committed step: an expired value of the bottom table
/// that no memtable has an entry for is dropped, one that an APPEND or a PERSIST in a memtable builds on is kept,
/// and after a restart those records are replayed over it.
fn cleanup_keeps_what_the_memtables_build_on(shadow: bool) {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let cfg = ::lsm::LevelConfig::for_area(lsm_info(c).area_pages);
    // Values of about a page each. The shadow mode needs a bottom table of nearly the target size (below).
    let n = if shadow { cfg.target_table_pages as usize - 20 } else { 120 };
    // Deletes that make a cleanup worth it: more than one in `lsm::CLEANUP_DELETES` of the bottom level's entries.
    let nd = n / ::lsm::CLEANUP_DELETES as usize + 1;
    let k = keys_of(c, n, "exp-cleanup");
    let (dels, timed, rest) = (&k[..nd], &k[nd..nd + 3], &k[nd + 3..]);
    let (ke, ka, kp) = (&timed[0], &timed[1], &timed[2]);
    // The bottom table: values of about a page and the three timed ones.
    put_timed(&[(ke, b"val", at), (ka, b"val", at), (kp, b"val", at)]);
    let big = |key: &[u8]| [key, &[b'c'; 4000][..]].concat();
    for chunk in dels.iter().chain(rest).collect::<Vec<_>>().chunks(8) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"SET", key, &big(key)], OK);
        }
        s.run("SET");
    }
    flush_to_tables(&[c]);
    let i = force_compaction(c);
    assert!(i.l0 == 0 && i.tables == 1 && i.entries == n as u64, "not one table below L0: {i:?}");
    // Above it: enough tombstones to make a cleanup worth it.
    let mut s = Script::default();
    for key in dels {
        s.add(&[b"DEL", key], &int(1));
    }
    s.run("DEL");
    flush_to_tables(&[c]);
    // In the memtable and the log only.
    persist(kp, Some((b"val", at)), 3);
    expect(&cmd(&[b"APPEND", ka, b"+x"]), &int(5), "APPEND");
    advance_to(at);
    let before = lsm_info(c);
    let (n, nd) = (n as u64, nd as u64);
    assert_eq!((before.l0, before.tables, before.entries, before.tombstones), (1, 2, n + nd, nd), "{before:?}");
    // The merge mode is taken while the free pages, less what the cleanup leaves for a flush (`flush_pages`), hold
    // `LevelConfig::room_for` every table: those above the bottom level and the bottom table.
    assert_eq!(cfg.target_table_pages, before.target_pages, "{before:?}");
    let merge_room = cfg.room_for(before.used_pages);
    let free = before.area_pages - before.used_pages;
    assert_eq!(before.reclaiming, 0, "{before:?}");
    if shadow {
        // The freeze size (which sets `flush_pages`: nine eighths of it and a page's slack) is chosen so that a
        // little less than the merge's room is left: the shadow mode is taken, and its one output (an extent for a
        // table of the target size, which the bottom table is just under) still fits.
        let left = merge_room - 4;
        assert!(free > left + 16, "{before:?}");
        let pages = (free - left - 8) * 8 / 9;
        run_on(c, freeze_at_here, pages as usize * 4096).expect("run_on");
    }
    let keep = lsm_info(c).flush_pages;
    assert!(keep < free, "the cleanup leaves the whole area to a flush: {before:?}");
    assert_eq!(merge_room <= free - keep, !shadow, "not the mode the test is about: {keep} of {free} pages kept");
    if shadow {
        let left = free - keep;
        assert!(left > before.target_pages + 32, "no room for the output: {left} pages left: {before:?}");
    }
    // Its flush refused for room and the core full: the compactor's next run is a cleanup. The store with the two
    // writes stays frozen, in memory.
    lsm::TABLE_LIMIT[c].store(1, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(before.area_pages, Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    freeze(c);
    let i = wait_for(c, "the cleanup's end", |i| i.stats.cleanups_done > before.stats.cleanups_done && !i.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    let s = &i.stats;
    assert_eq!(
        (s.cleanups, s.cleanup_steps, s.cleanups_done, s.compactions_stale),
        (
            before.stats.cleanups + 1,
            before.stats.cleanup_steps + 1,
            before.stats.cleanups_done + 1,
            before.stats.compactions_stale
        ),
        "{i:?}"
    );
    // One step committed: one expired value dropped, two kept for the memtable's entries.
    assert_eq!(drops_since(&before.stats, s), (0, 1, 2, 0), "{i:?}");
    assert_eq!((i.frozen, s.flushes), (1, before.stats.flushes), "the store with the two writes was flushed: {i:?}");
    if shadow {
        // The tables above stay; the bottom lost the eight deleted keys and the dropped one.
        assert_eq!((i.l0, i.entries, i.tombstones), (1, n - 1, nd), "not the shadow mode: {i:?}");
    } else {
        assert_eq!((i.l0, i.entries, i.tombstones), (0, n - nd - 1, 0), "not the merge mode: {i:?}");
    }
    let check = |what: &str| {
        let mut s = Script::default();
        s.add(&[b"GET", kp], &bulk(b"val")).add(&[b"GET", ka], NIL).add(&[b"GET", ke], NIL);
        for key in dels {
            s.add(&[b"GET", key], NIL);
        }
        for key in rest.iter().step_by(13) {
            s.add(&[b"GET", key], &bulk(&big(key)));
        }
        s.run(what);
    };
    check("after the cleanup");
    lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    let replayed = recover(c);
    assert!(replayed >= 2, "{replayed} records replayed, the test wrote 2 after the last flush");
    check("after the restart");
    wait_quiet(&mut [], &mut Shared::new());
}

fn freeze_at_here(bytes: usize) -> u64 {
    lsm::set_freeze_at(bytes);
    0
}

#[test_case]
fn expiry_a_cleanup_in_the_merge_mode_keeps_what_the_memtables_build_on() {
    cleanup_keeps_what_the_memtables_build_on(false);
}

#[test_case]
fn expiry_a_cleanup_in_the_shadow_mode_keeps_what_the_memtables_build_on() {
    cleanup_keeps_what_the_memtables_build_on(true);
}

// ---------------------------------------------------------------------------------------------------------------------
// Drops, hardened (roadmap 8.2b-iii): a tombstone kept above a deeper copy, the boundary, counters of flushes and
// compactions that a FLUSHALL made moot

/// A core's range in `expiry_a_compaction_keeps_the_tombstone_of_an_expired_value_above_a_deeper_copy`: a table area
/// small enough that 2 MiB outgrow its base level's size, so that L0 compacts into the level above the bottom one.
const SMALL_RANGE: u64 = 36 << 20;

/// An expired table value becomes a tombstone that *stays* while a deeper level may hold its key: the older copy
/// there was not merged with it and must not come back, now or after a restart. (In the other tests L0 compacts
/// straight into the last level, where the tombstone goes at once.) Here the bottom level is larger than the base
/// level's size, so L0 compacts into the level above it: the expired value whose key lies in the bottom level's
/// tables is written as a tombstone, as a DEL's is; the one whose key lies below all of them goes without one; both
/// are counted. A second compaction then merges that table into the bottom level, where the tombstones go together
/// with the copies they hid.
#[test_case]
fn expiry_a_compaction_keeps_the_tombstone_of_an_expired_value_above_a_deeper_copy() {
    let _s = Session::start_with_range(SMALL_RANGE);
    hold_compactions();
    let c = (get_cpu_id() + 1) % cpu_count();
    let base_pages = ::lsm::LevelConfig::for_area(lsm_info(c).area_pages).base_level_pages;
    // Values of about a page each: a quarter more than the base level's size.
    let n = (base_pages + base_pages / 4) as usize;
    let mut k = keys_of(c, n + 1, "exp-deep");
    k.sort();
    // Below every key of the bottom level; in the middle of it (twice).
    let low = k.remove(0);
    let (mid, del) = (&k[n / 3], &k[2 * n / 3]);
    let big = |key: &[u8]| [key, &[b'd'; 4000][..]].concat();
    let old = |key: &Vec<u8>| if key == mid || key == del { b"old".to_vec() } else { big(key) };
    for chunk in k.chunks(8) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"SET", key, &old(key)], OK);
        }
        s.run("SET");
    }
    flush_to_tables(&[c]);
    let bottom = force_compaction(c);
    assert!(bottom.l0 == 0 && bottom.entries == n as u64, "core {c}: not everything below L0: {bottom:?}");
    assert!(bottom.levels_pages > base_pages, "core {c}: the bottom level is within the base size: {bottom:?}");
    let at = time::wall::wall_ms() + HOUR;
    put_timed(&[(&low, b"new", at), (mid, b"new", at)]);
    expect(&cmd(&[b"DEL", del]), &int(1), "DEL");
    flush_to_tables(&[c]);
    let mut s = Script::default();
    s.add(&[b"GET", &low], &bulk(b"new")).add(&[b"GET", mid], &bulk(b"new")).add(&[b"GET", del], NIL);
    s.run("before the expiry");
    advance_to(at);
    let before = lsm_info(c);
    let n = n as u64;
    assert_eq!((before.l0, before.entries, before.tombstones), (1, n + 3, 1), "core {c}: {before:?}");
    let i = force_compaction(c);
    // Both expired values were dropped as values; one left a tombstone, next to the DEL's, in a table of its own
    // above the bottom level (merged into the bottom level they would both be gone, with the copies below them).
    assert_eq!(drops_since(&before.stats, &i.stats), (0, 2, 0, 0), "core {c}: {i:?}");
    assert_eq!((i.l0, i.tables, i.entries, i.tombstones), (0, before.tables, n + 2, 2), "core {c}: {i:?}");
    let check = |what: &str| {
        let mut s = Script::default();
        s.add(&[b"GET", &low], NIL).add(&[b"GET", mid], NIL).add(&[b"GET", del], NIL);
        s.add(&[b"EXISTS", mid], &int(0)).add(&[b"STRLEN", mid], &int(0));
        for key in [&k[0], &k[n as usize / 3 + 1], &k[n as usize - 1]] {
            s.add(&[b"GET", key], &bulk(&big(key)));
        }
        s.run(what);
    };
    check("after the compaction above the bottom level");
    restart(&[c]);
    let r = lsm_info(c);
    assert_eq!((r.tables, r.entries, r.tombstones), (i.tables, n + 2, 2), "core {c}, restarted: {r:?}");
    check("after the restart, from the tables alone");
    // The table with the tombstones into the bottom level: they go, with the two copies they hid.
    let j = force_compaction(c);
    assert_eq!((j.l0, j.entries, j.tombstones), (0, n - 2, 0), "core {c}: {j:?}");
    assert_eq!(drops_since(&r.stats, &j.stats), (0, 0, 0, 0), "core {c}: tombstones are not expired values: {j:?}");
    check("after the compaction into the bottom level");
    restart(&[c]);
    check("after the second restart");
    wait_quiet(&mut [], &mut Shared::new());
}

/// The three timed keys of one try of the boundary tests, in key order: one that expires at the try's time, one a
/// millisecond later, and (last, so that it is judged last) one that expires at the try's time and that a memtable
/// entry keeps.
fn edge_keys(c: usize, tag: &str, i: usize) -> [Vec<u8>; 3] {
    let mut k = keys_of(c, 3, &format!("{tag}-{i}"));
    k.sort();
    [k[0].clone(), k[1].clone(), k[2].clone()]
}

/// Empties core `c` between two tries of a boundary test.
fn start_over(c: usize) {
    expect(&cmd(&[b"FLUSHALL"]), OK, "FLUSHALL");
    let i = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables && i.frozen == 0 && !i.flushing);
    assert!(!i.broken && !i.compacting, "core {c}: {i:?}");
}

/// On an AP, as a call (served at the start of a pass, right after the pass read the clock into the cached time):
/// puts the clock exactly at `arg` (Unix ms, still ahead) at the start of a millisecond and this core's cached time
/// with it, then moves the clock, and only the clock, one more millisecond ahead, and lets the flusher go. The
/// flusher runs among the tasks of this same pass, whose cached time is the one returned: the expiry asked for, a
/// millisecond behind the clock.
fn flush_in_a_pass_at_here(arg: usize) -> u64 {
    let at = arg as u64;
    let tick = time::wall::wall_ms();
    assert!(tick < at, "the clock is already past {at}");
    while time::wall::wall_ms() == tick {
        core::hint::spin_loop();
    }
    time::wall::advance_for_test(at - time::wall::wall_ms());
    let cached = reactor::refresh_now();
    time::wall::advance_for_test(1);
    assert!(time::wall::wall_ms() > cached, "the clock is not ahead of the cached time");
    lsm::FLUSH_HOLD[get_cpu_id()].store(false, Ordering::SeqCst);
    lsm::kick_flusher_here();
    cached
}

/// A flush judges by its core's cached time, the one the commands of that pass judge by, and exactly: in a pass
/// whose cached time is `T` while the clock itself already reads `T + 1`, a value whose expiry is `T` goes in as a
/// tombstone (`now >= expiry`) and a value whose expiry is `T + 1` goes in as it is. By the clock that second value
/// has expired, but a command of the same pass still sees it alive and may log a record that builds on it.
///
/// The store is small, so the flusher judges all of it in its first run, in the pass of the call that woke it
/// (`flush_in_a_pass_at_here`). A try counts when that pass's cached time came out as exactly `T` (it does unless
/// the millisecond ended inside the call).
#[test_case]
fn expiry_a_flush_judges_by_the_cached_time_of_its_pass_exactly_at_the_expiry() {
    const TRIES: usize = 16;
    let _s = Session::start();
    hold_compactions();
    let c = (get_cpu_id() + 1) % cpu_count();
    assert_ne!(c, 0, "the boot CPU serves no calls: its flusher would not run in the call's pass");
    let base = time::wall::wall_ms();
    let mut hit = None;
    for n in 0..TRIES {
        let at = base + (n as u64 + 1) * HOUR;
        let what = &format!("try {n}");
        let [a, b, m] = edge_keys(c, "exp-edge-flush", n);
        lsm::FLUSH_HOLD[c].store(true, Ordering::SeqCst);
        put_timed(&[(&a, b"v", at), (&b, b"v", at + 1), (&m, b"v", at)]);
        freeze(c);
        // A newer entry for the last key, in the active store; its reply makes every record durable, so the flusher
        // waits for nothing before it judges.
        expect(&cmd(&[b"DEL", &m]), &int(1), what);
        let before = lsm_info(c);
        assert_eq!((before.frozen, before.tables, before.flushing), (1, 0, false), "{what}: {before:?}");
        let cached = run_on(c, flush_in_a_pass_at_here, at as usize).expect("run_on");
        assert!(cached >= at, "{what}: core {c}'s cached time {cached} did not follow the clock to {at}");
        let i = wait_for(c, "the flush", |i| i.stats.flushes > before.stats.flushes && !i.flushing);
        assert_eq!((i.stats.flushes, i.frozen, i.tables), (before.stats.flushes + 1, 0, 1), "{what}: {i:?}");
        assert_eq!(i.stats.flushes_dropped, before.stats.flushes_dropped, "{what}: {i:?}");
        assert_eq!(i.stats.flush_restarts, before.stats.flush_restarts, "{what}: the counts below are per pass");
        let (flushed, compacted, kept, held) = drops_since(&before.stats, &i.stats);
        // The last key was judged as expired and kept for its newer entry: the store was judged at `at` or later.
        assert_eq!((compacted, kept, held, i.entries), (0, 1, 0, 3), "{what}: {i:?}");
        assert_eq!(flushed, i.tombstones, "{what}: {i:?}");
        assert!(flushed >= 1, "{what}: a value whose expiry {at} is the cached time {cached} was not dropped: {i:?}");
        if cached == at {
            assert_eq!(
                flushed,
                1,
                "{what}: the value expiring at {} was dropped in a pass whose cached time was {at}: judged by a \
                 fresher clock than the pass's cached time (or not in the pass that woke the flusher): {i:?}",
                at + 1
            );
            hit = Some(n);
            break;
        }
        start_over(c);
    }
    let n = hit.unwrap_or_else(|| panic!("no call put the cached time exactly at the expiry in {TRIES} tries"));
    info!("    a flush judged its store in a pass whose cached time was exactly the expiry in try {}", n + 1);
    wait_quiet(&mut [], &mut Shared::new());
}

/// The cached time of the pass in which `watch_kept` saw the count it waited for (0: not yet).
static KEPT_SEEN_AT: AtomicU64 = AtomicU64::new(0);

/// A task for the test's own core: done once the core's `expiry_kept` is above `before`, leaving the cached time of
/// that poll in `KEPT_SEEN_AT`. It asks to be polled again each time, which the executor does after the tasks queued
/// before it, in the same pass while the pass's budget lasts: queued behind the compactor, it sees the count in the
/// pass in which the compactor's step judged, at that pass's cached time. If it comes to look only in a later pass
/// the time it leaves is later, never earlier.
async fn watch_kept(before: u64) {
    core::future::poll_fn(|cx| {
        if lsm::inspect().is_some_and(|i| i.stats.expiry_kept > before) {
            KEPT_SEEN_AT.store(reactor::now_ms(), Ordering::SeqCst);
            core::task::Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            core::task::Poll::Pending
        }
    })
    .await
}

/// The boundary in a compaction: a step whose cached time is exactly `T` drops a table value whose expiry is `T`
/// (`now >= expiry`) and keeps one whose expiry is `T + 1` (the rule's clock is the core's cached time, read once
/// per step).
///
/// The compaction runs on the test's own core, where nothing runs between two passes that the test asks for. It is
/// paused after its begin and let go for one pass, which sends its first read; time passes without a pass (the
/// device reads); one pass takes the read in, which queues the compactor. Then the watcher is queued behind it
/// (`watch_kept`), the clock is put exactly at `T`, at the start of a millisecond, and the next pass runs the
/// compactor's merge step and the watcher. The first read is the block of the timed keys alone (the block after it
/// holds one value larger than a read). A try counts when the watcher saw the last timed key judged (a memtable
/// entry keeps it: `expiry_kept` counts it in that step) in a pass whose cached time was `T`; other tries show only
/// that the value expiring at `T` goes.
#[test_case]
fn expiry_a_compaction_run_exactly_at_the_expiry_drops_that_value_and_keeps_the_next() {
    const TRIES: usize = 48;
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let base = time::wall::wall_ms();
    // After the timed keys in key order: a value of more pages than one read takes (`LevelConfig::read_pages`), in
    // a block of its own.
    let large = keys_of(me, 1, "exp-edge-compact~large").remove(0);
    let read_pages = ::lsm::LevelConfig::for_area(lsm_info(me).area_pages).read_pages as usize;
    let mut hit = None;
    for n in 0..TRIES {
        let at = base + (n as u64 + 1) * HOUR;
        let what = &format!("try {n}");
        let [a, b, m] = edge_keys(me, "exp-edge-compact", n);
        assert!(large > m, "{what}: the large value sorts before the timed keys");
        put_timed(&[(&a, b"v", at), (&b, b"v", at + 1), (&m, b"v", at)]);
        expect(&cmd(&[b"SET", &large, &vec![b'f'; (read_pages + 8) * 4096]]), OK, what);
        flush_to_tables(&[me]);
        // A memtable entry for the last timed key (the DEL reads the table: the value is alive).
        expect(&cmd(&[b"DEL", &m]), &int(1), what);
        let before = lsm_info(me);
        assert_eq!((before.l0, before.tables, before.entries, before.compacting), (1, 1, 4, false), "{what}");
        assert!(before.used_pages > read_pages as u64, "{what}: the table fits one read: {before:?}");
        pause_in_a_compaction(me);
        // One pass: the pause ends, the first step asks for the first read, and the pass's end sends it.
        lsm::COMPACT_PAUSE[me].store(false, Ordering::SeqCst);
        reactor::block_on(YieldNow(false));
        assert!(time::wall::wall_ms() < at, "{what}: the expiry passed before the merge");
        let read_by = time::now() + Duration::from_millis(5);
        while time::now() < read_by {
            core::hint::spin_loop();
        }
        // One pass: its end takes the read in and queues the compactor. Nothing was merged yet.
        reactor::block_on(YieldNow(false));
        let i = lsm::inspect().expect("this core's engine");
        assert!(i.compacting && i.stats.expiry_kept == before.stats.expiry_kept, "{what}: merged already: {i:?}");
        KEPT_SEEN_AT.store(0, Ordering::SeqCst);
        assert!(reactor::spawn(watch_kept(before.stats.expiry_kept)).is_ok(), "{what}: no task slot for the watcher");
        // The clock exactly at the expiry, from the start of a millisecond; then the pass that merges.
        let tick = time::wall::wall_ms();
        while time::wall::wall_ms() == tick {
            core::hint::spin_loop();
        }
        time::wall::advance_for_test(at - time::wall::wall_ms());
        let deadline = time::now() + Duration::from_secs(20);
        let judged = loop {
            reactor::block_on(YieldNow(false));
            let seen = KEPT_SEEN_AT.load(Ordering::SeqCst);
            if seen != 0 {
                break seen;
            }
            let i = lsm::inspect().expect("this core's engine");
            assert!(i.compacting, "{what}: the compaction ended and judged nothing: {i:?}");
            assert!(time::now() < deadline, "{what}: nothing judged in 20 s: {i:?}");
        };
        assert!(judged >= at, "{what}: judged at {judged}, before the clock was put at {at}");
        let i = wait_for(me, "the compaction", |i| i.stats.compactions > before.stats.compactions && !i.compacting);
        assert_eq!(i.stats.compactions, before.stats.compactions + 1, "{what}: {i:?}");
        assert_eq!(i.stats.compactions_stale, before.stats.compactions_stale, "{what}: abandoned: {i:?}");
        assert_eq!(i.stats.flushes, before.stats.flushes, "{what}: a flush ran: {i:?}");
        let (flushed, compacted, kept, held) = drops_since(&before.stats, &i.stats);
        assert_eq!((flushed, kept, held, i.l0, i.tombstones), (0, 1, 0, 0, 0), "{what}: {i:?}");
        // Nothing lies below: a dropped value leaves no tombstone.
        assert_eq!(i.entries, 4 - compacted, "{what}: {i:?}");
        assert!(compacted >= 1, "{what}: a value whose expiry is {at} was not dropped by {judged}: {i:?}");
        if judged == at {
            assert_eq!(compacted, 1, "{what}: judged at {at}, a value expiring at {} was dropped: {i:?}", at + 1);
            hit = Some(n);
            break;
        }
        // Judged at some cached time up to `judged`: the second value may have gone or not.
        assert!(compacted <= 2, "{what}: {i:?}");
        info!("    {what}: judged by {} ms after the expiry, {compacted} dropped", judged - at);
        start_over(me);
    }
    let n = hit.unwrap_or_else(|| panic!("no compaction judged its table exactly at the expiry in {TRIES} tries"));
    info!("    a compaction judged its table in a step whose cached time was exactly the expiry in try {}", n + 1);
    wait_quiet(&mut [], &mut Shared::new());
}

/// The entries a flush judges after a FLUSHALL dropped its store are kept as they are and counted as held, not
/// judged against the stores that came after the FLUSHALL (which have none of its keys: every one of these values
/// would go, or, by the stores' own refusal, count as kept). The store's first entries in key order are values of
/// more than a page without an expiry, more than one table write holds, so the flush waits for a table write before
/// it comes to the expired values; the FLUSHALL lands in that wait (`flushall_at_the_first_wait_of_the_flush`). The
/// store has fewer entries than the flush adds between two looks at its generation, so every expired value is
/// judged after the FLUSHALL and before the flush sees that its store is gone. The flush is abandoned and counts no
/// dropped value.
///
/// (What holds them is the FLUSHALL's pending table removal as much as the changed generation: a FLUSHALL that
/// drops a frozen store always asks for a removal, and only the flusher, busy with this flush, carries it out. So
/// the two checks of `judge_expired` cannot be told apart here; without both, the stores' own refusal counts the
/// values as kept, which this test refuses.)
#[test_case]
fn expiry_a_flush_holds_what_it_judges_after_a_flushall_dropped_its_store() {
    // Values of two pages each: more than the `IO_PAGES` of one table write.
    const PLAIN: usize = lsm::IO_PAGES / 2 + 8;
    const TIMED: usize = 100;
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    // In key order: the plain values, then the timed ones.
    let (plain, timed) = (keys_of(me, PLAIN, "exp-gen-a"), keys_of(me, TIMED, "exp-gen-b"));
    for chunk in plain.chunks(8) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"SET", key, &[b'g'; 5000]], OK);
        }
        s.run("SET");
    }
    let items: Vec<(&[u8], &[u8], u64)> = timed.iter().map(|key| (key.as_slice(), &b"val"[..], at)).collect();
    put_timed(&items);
    // Its reply waits for the log: every record is durable, the flusher waits for none.
    expect(&cmd(&[b"DEL", &keys_of(me, 1, "exp-gen-none")[0]]), &int(0), "DEL");
    advance_to(at);
    let before = lsm_info(me);
    assert_eq!((before.frozen, before.tables), (0, 0), "{before:?}");
    freeze(me);
    flushall_at_the_first_wait_of_the_flush(me);
    let i = wait_for(me, "the FLUSHALL's end", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables && !i.flushing);
    assert_eq!(i.stats.flushes_dropped, before.stats.flushes_dropped + 1, "the flush was not abandoned: {i:?}");
    assert_eq!(i.stats.flushes, before.stats.flushes, "{i:?}");
    let (flushed, compacted, kept, held) = drops_since(&before.stats, &i.stats);
    assert_eq!((flushed, compacted), (0, 0), "an abandoned flush counted drops: {i:?}");
    assert_eq!(kept, 0, "entries of a dropped store were judged against the stores after the FLUSHALL: {i:?}");
    assert_eq!(held, TIMED as u64, "the expired values, all judged after the FLUSHALL: {i:?}");
    let gone = [cmd(&[b"GET", &timed[0]]), cmd(&[b"GET", &plain[0]]), cmd(&[b"DBSIZE"])].concat();
    expect(&gone, &[NIL, NIL, &int(0)[..]].concat(), "after the FLUSHALL");
    restart(&[me]);
    expect(&gone, &[NIL, NIL, &int(0)[..]].concat(), "after the restart");
    wait_quiet(&mut [], &mut Shared::new());
}

/// A FLUSHALL after a flush finished its table and before its commit: the flush commits what it decided before (its
/// expired values as tombstones, counted), and the removal takes that table with the others. Nothing comes back, the
/// older copies in the older table included, also after a restart.
#[test_case]
fn expiry_a_flush_past_its_finish_commits_its_tombstones_and_a_flushall_removes_them() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {c}");
        let at = time::wall::wall_ms() + HOUR;
        let k = keys_of(c, 4, "exp-commit");
        let mut s = Script::default();
        for key in &k {
            s.add(&[b"SET", key, b"old"], OK);
        }
        s.run(what);
        flush_to_tables(&[c]);
        put_timed(&[(&k[0], b"new", at), (&k[1], b"new", at), (&k[2], b"new", at)]);
        expect(&cmd(&[b"SET", &k[3], b"new"]), OK, what);
        advance_to(at);
        let before = lsm_info(c);
        assert_eq!((before.tables, before.frozen), (1, 0), "{what}: {before:?}");
        lsm::COMMIT_HOLD[c].store(true, Ordering::SeqCst);
        freeze(c);
        until(&mut [], &mut Shared::new(), "the flush to reach its commit", |_| {
            lsm::COMMIT_WAITING[c].load(Ordering::SeqCst)
        });
        // Its table is built and finished: the three values were judged. Nothing is counted before the commit.
        let built = lsm_info(c);
        assert_eq!(drops_since(&before.stats, &built.stats), (0, 0, 0, 0), "{what}: {built:?}");
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        let waiting = lsm_info(c);
        assert!(waiting.drop_tables && waiting.flushing && waiting.tables == 1, "{what}: {waiting:?}");
        assert!(lsm::COMMIT_WAITING[c].load(Ordering::SeqCst), "{what}: the flush went on under its hold");
        lsm::COMMIT_HOLD[c].store(false, Ordering::SeqCst);
        let i = wait_for(c, "the FLUSHALL's end", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables && !i.flushing);
        // Committed, not abandoned, with its three tombstones; then removed with the older table.
        assert_eq!(i.stats.flushes, before.stats.flushes + 1, "{what}: {i:?}");
        assert_eq!(i.stats.flushes_dropped, before.stats.flushes_dropped, "{what}: {i:?}");
        assert_eq!(drops_since(&before.stats, &i.stats), (3, 0, 0, 0), "{what}: {i:?}");
        assert!(i.stats.removals > before.stats.removals && !i.broken, "{what}: {i:?}");
        let mut gone = Script::default();
        for key in &k {
            gone.add(&[b"GET", key], NIL);
        }
        gone.add(&[b"DBSIZE"], &int(0));
        gone.run(what);
        restart(&[c]);
        let r = lsm_info(c);
        assert_eq!((r.tables, r.frozen), (0, 0), "{what}, restarted: {r:?}");
        gone.run(&format!("{what}, after the restart"));
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// A compaction that is abandoned counts the values it kept (the questions are counted step by step) and no dropped
/// value (those are counted at a commit). The compaction is paused after its begin; a FLUSHALL removes its inputs;
/// two of its keys are written again; released, it merges (two expired values have a memtable entry now, the third
/// has none and would go) and finds its inputs gone when it comes to commit.
#[test_case]
fn expiry_a_compaction_abandoned_after_a_flushall_counts_what_it_kept_and_no_drops() {
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {c}");
        let at = time::wall::wall_ms() + HOUR;
        let k = keys_of(c, 4, "exp-stale");
        put_timed(&[(&k[0], b"val", at), (&k[1], b"val", at), (&k[2], b"val", at)]);
        expect(&cmd(&[b"SET", &k[3], b"plain"]), OK, "SET");
        flush_to_tables(&[c]);
        advance_to(at);
        pause_in_a_compaction(c);
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        let removed = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables);
        assert!(removed.compacting, "{what}: the compaction ended before the FLUSHALL: {removed:?}");
        let mut s = Script::default();
        s.add(&[b"SET", &k[0], b"again"], OK).add(&[b"SET", &k[1], b"again"], OK);
        s.run(what);
        let before = lsm_info(c);
        assert!(before.compacting && !before.drop_tables, "{what}: {before:?}");
        lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
        let i = wait_for(c, "the compaction's end", |i| !i.compacting);
        assert_eq!(i.stats.compactions_stale, before.stats.compactions_stale + 1, "{what}: not abandoned: {i:?}");
        assert_eq!(i.stats.compactions, before.stats.compactions, "{what}: {i:?}");
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 2, 0), "{what}: {i:?}");
        assert!(i.tables == 0 && !i.broken, "{what}: {i:?}");
        let mut check = Script::default();
        check.add(&[b"GET", &k[0]], &bulk(b"again")).add(&[b"GET", &k[1]], &bulk(b"again"));
        check.add(&[b"GET", &k[2]], NIL).add(&[b"GET", &k[3]], NIL).add(&[b"DBSIZE"], &int(2));
        check.run(what);
        restart(&[c]);
        check.run(&format!("{what}, after the restart"));
        // The next core's FLUSHALL must find nothing here.
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        wait_for(c, "the second FLUSHALL's end", |i| i.tables == 0 && !i.drop_tables && i.frozen == 0);
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// A compaction that sees at a yield that a FLUSHALL came is abandoned there, with what it refused until then
/// counted (as held: the FLUSHALL's table removal waits) and no dropped value. A compaction yields after
/// `COMPACT_STEP` entries merged in one step without a page to write: here its first entries are three expired
/// values, written as they are for the pending removal, and then tombstones that go (nothing lies below), more than
/// a step's worth.
#[test_case]
fn expiry_a_compaction_stale_at_a_yield_counts_what_it_held_and_no_drops() {
    const DELS: usize = lsm::COMPACT_STEP + 88;
    let _s = Session::start();
    hold_compactions();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let what = &format!("core {c}");
        let at = time::wall::wall_ms() + HOUR;
        // In key order: the timed keys, then the deleted ones.
        let (timed, dels) = (keys_of(c, 3, "exp-yield-a"), keys_of(c, DELS, "exp-yield-b"));
        // A table, so that a DEL leaves a tombstone in the memtable.
        expect(&cmd(&[b"SET", &keys_of(c, 1, "exp-yield-c")[0], b"older"]), OK, what);
        flush_to_tables(&[c]);
        put_timed(&[(&timed[0], b"val", at), (&timed[1], b"val", at), (&timed[2], b"val", at)]);
        for chunk in dels.chunks(64) {
            let mut s = Script::default();
            for key in chunk {
                s.add(&[b"SET", key, b"x"], OK).add(&[b"DEL", key], &int(1));
            }
            s.run(what);
        }
        flush_to_tables(&[c]);
        advance_to(at);
        let tables = lsm_info(c);
        assert_eq!((tables.l0, tables.entries, tables.tombstones), (2, DELS as u64 + 4, DELS as u64), "{what}");
        pause_in_a_compaction(c);
        lsm::DROP_HOLD[c].store(true, Ordering::SeqCst);
        expect(&cmd(&[b"FLUSHALL"]), OK, what);
        let before = lsm_info(c);
        assert!(before.drop_tables && before.compacting && before.tables == 2, "{what}: {before:?}");
        lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
        let i = wait_for(c, "the compaction's end", |i| !i.compacting);
        assert_eq!(i.stats.compactions_stale, before.stats.compactions_stale + 1, "{what}: not abandoned: {i:?}");
        assert_eq!(i.stats.compactions, before.stats.compactions, "{what}: it committed: {i:?}");
        assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 0, 3), "{what}: {i:?}");
        // Its inputs are as they were; the removal is still to come.
        assert!(i.drop_tables && i.tables == 2 && i.entries == tables.entries && !i.broken, "{what}: {i:?}");
        lsm::DROP_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        let i = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables);
        assert!(!i.broken, "{what}: {i:?}");
        expect(&[cmd(&[b"GET", &timed[0]]), cmd(&[b"DBSIZE"])].concat(), &[NIL, &int(0)[..]].concat(), what);
    }
    wait_quiet(&mut [], &mut Shared::new());
}

// ---------------------------------------------------------------------------------------------------------------------
// Cleanup by expiry (roadmap 8.2b-iv): what a cleanup is worth counts expired entries, and no table twice

/// A value of about a page for `key`.
fn page_value(key: &[u8]) -> Vec<u8> {
    [key, &[b'c'; 4000][..]].concat()
}

/// One table below L0 on core `c` (the tests' own core), nothing above it: `n` keys with values of about a page.
fn bottom_table(c: usize, n: usize, tag: &str) -> Vec<Vec<u8>> {
    let k = keys_of(c, n, tag);
    for chunk in k.chunks(8) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"SET", key, &page_value(key)], OK);
        }
        s.run("SET");
    }
    flush_to_tables(&[c]);
    let i = force_compaction(c);
    assert!(i.l0 == 0 && i.tables == 1 && i.entries == n as u64, "not one table below L0: {i:?}");
    k
}

/// DEL of every key in `keys`, each deleting one.
fn del_each(keys: &[Vec<u8>], what: &str) {
    for chunk in keys.chunks(32) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"DEL", key], &int(1));
        }
        s.run(what);
    }
}

/// Sets core `c`'s freeze size (it sets `flush_pages`, what a cleanup leaves free: nine eighths of it and a page's
/// slack) so that a little less than a merge-mode cleanup's room is left: the next cleanup takes the shadow mode, and
/// its one output (an extent for a table of the target size, which the bottom table is under) still fits. As in
/// `cleanup_keeps_what_the_memtables_build_on`.
fn leave_room_for_the_shadow_mode_only(c: usize) {
    let i = lsm_info(c);
    let cfg = ::lsm::LevelConfig::for_area(i.area_pages);
    assert_eq!(cfg.target_table_pages, i.target_pages, "{i:?}");
    assert_eq!(i.reclaiming, 0, "{i:?}");
    // What the merge mode needs free: room for the tables above the bottom level and its largest table.
    let merge_room = i.merge_room.expect("a level below L0 holds tables").0;
    let free = i.area_pages - i.used_pages;
    let left = merge_room - 4;
    assert!(free > left + 16, "{i:?}");
    let pages = (free - left - 8) * 8 / 9;
    run_on(c, freeze_at_here, pages as usize * 4096).expect("run_on");
    let j = lsm_info(c);
    let keep = j.flush_pages;
    assert!(keep < free && merge_room > free - keep, "not the shadow mode: {keep} of {free} pages kept: {i:?}");
    assert_eq!(j.merge_room, Some((merge_room, free - keep)), "{j:?}");
    assert!(free - keep > i.target_pages + 32, "no room for the output: {} pages left: {i:?}", free - keep);
}

/// The cleanup core `c` would begin now takes the merge mode, by the engine's rule, with `margin` pages to spare
/// (for a small table that lands before it begins).
fn the_merge_mode_fits(c: usize, margin: u64, what: &str) {
    let i = lsm_info(c);
    assert_eq!(i.reclaiming, 0, "{what}: {i:?}");
    let (needed, free) = i.merge_room.expect("a level below L0 holds tables");
    assert!(needed + margin <= free, "{what}: not the merge mode ({needed} pages needed, {free} free): {i:?}");
}

/// Makes core `c` full for good with its active store (it has entries) waiting for a flush that is refused, as the
/// 8.2b-iii cleanup tests do, and lets the compactor go: its next run is a cleanup. Returns the states before it
/// and at its end; the compactor is held again.
fn full_then_a_cleanup(c: usize) -> (lsm::LsmInfo, lsm::LsmInfo) {
    let before = lsm_info(c);
    lsm::TABLE_LIMIT[c].store(1, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(before.area_pages, Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    freeze(c);
    let i = wait_for(c, "the cleanup's end", |i| i.stats.cleanups_done > before.stats.cleanups_done && !i.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    let s = &i.stats;
    assert_eq!(
        (s.cleanups, s.cleanup_steps, s.cleanups_done, s.compactions_stale),
        (
            before.stats.cleanups + 1,
            before.stats.cleanup_steps + 1,
            before.stats.cleanups_done + 1,
            before.stats.compactions_stale
        ),
        "{i:?}"
    );
    assert!(i.disk_full && i.frozen == 1 && s.flushes == before.stats.flushes, "the store that waits: {i:?}");
    (before, i)
}

/// Wakes core `c`'s compactor (the tests hold it otherwise) and waits until it looked at what to do after that wake
/// and nothing runs any more: the state then. The compactor is held again.
fn the_compactor_looks(c: usize) -> lsm::LsmInfo {
    let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, false);
    until(&mut [], &mut Shared::new(), "the compactor to look", |_| lsm::COMPACT_RUNS[c].load(Ordering::SeqCst) > runs);
    let i = wait_for(c, "the compactor's end", |i| !i.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    i
}

/// The store that waits on a full core lands in a table: the flush refused for the test's table limit goes ahead.
/// The core is full again at its commit (the floor is the whole area).
fn the_waiting_store_lands(c: usize) -> lsm::LsmInfo {
    let before = lsm_info(c);
    assert!(before.frozen == 1 && before.disk_full, "{before:?}");
    lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
    run_on(c, kick_flusher_here, 0).expect("run_on");
    let i = wait_for(c, "the waiting store's flush", |i| i.frozen == 0 && !i.flushing && i.disk_full);
    assert_eq!((i.stats.flushes, i.tables), (before.stats.flushes + 1, before.tables + 1), "{i:?}");
    i
}

/// A table above the bottom level whose entries have all expired is worth a cleanup, by this core's cached time: on
/// a full core where no delete came in, the compactor finds nothing to do while the expiry is ahead; once the clock
/// passed it and a change event comes (a flush's commit), a cleanup runs, drops the expired values with the copies
/// under them, and writes are accepted again.
#[test_case]
fn expiry_a_table_of_expired_entries_is_worth_a_cleanup_that_ends_the_full_state() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let (n, nt) = (120usize, 48usize);
    let k = bottom_table(c, n, "exp-worth");
    let filler = keys_of(c, 3, "exp-worth-filler");
    // Above it: newer values of `nt` of its keys, all with the expiry, and one plain value. No tombstone.
    let timed: Vec<(&[u8], &[u8], u64)> = k[..nt].iter().map(|key| (key.as_slice(), &b"new"[..], at)).collect();
    put_timed(&timed);
    expect(&cmd(&[b"SET", &filler[0], b"plain"]), OK, "SET");
    flush_to_tables(&[c]);
    // Full from the next commit on, until a cleanup frees more than a flush's pages: the floor is the free pages now.
    run_on(c, freeze_at_here, SMALL).expect("run_on");
    let i = lsm_info(c);
    assert_eq!((i.l0, i.tables, i.tombstones), (1, 2, 0), "{i:?}");
    let free = i.area_pages - i.used_pages;
    assert!(i.flush_pages + 8 < nt as u64, "the cleanup frees too little to end the full state: {i:?}");
    lsm::FLOOR_PAGES[c].store(free + 1, Ordering::SeqCst);
    expect(&cmd(&[b"SET", &filler[1], b"plain"]), OK, "SET");
    freeze(c);
    let full = wait_for(c, "a full core", |i| i.frozen == 0 && !i.flushing && i.disk_full);
    assert_eq!(full.stats.disk_fulls, i.stats.disk_fulls + 1, "{full:?}");
    expect(&cmd(&[b"SET", &filler[2], b"x"]), DISK_FULL, "SET while full");
    // The expiry is ahead: the compactor looks and finds no cleanup worth it (and no compaction due).
    let looked = the_compactor_looks(c);
    let s = &looked.stats;
    assert_eq!((s.cleanups, s.compactions), (full.stats.cleanups, full.stats.compactions), "{looked:?}");
    assert!(looked.disk_full, "{looked:?}");
    advance_to(at);
    // A change event: a DEL (accepted while full) and its store's flush. The flush's commit wakes the compactor.
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    expect(&cmd(&[b"DEL", &k[nt]]), &int(1), "DEL while full");
    freeze(c);
    let i = wait_for(c, "the cleanup's end", |i| i.stats.cleanups_done > full.stats.cleanups_done && !i.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    let s = &i.stats;
    assert_eq!((s.cleanups, s.cleanups_done), (full.stats.cleanups + 1, full.stats.cleanups_done + 1), "{i:?}");
    // The merge mode (the area has room): the expired values went with the copies under them and the tables above.
    assert_eq!(drops_since(&full.stats, s), (0, nt as u64, 0, 0), "{i:?}");
    let left = (n - nt - 1) as u64 + 2;
    assert_eq!((i.l0, i.tables, i.entries, i.tombstones), (0, 1, left, 0), "{i:?}");
    assert!(!i.disk_full, "the cleanup's room did not end the full state: {i:?}");
    let mut s = Script::default();
    s.add(&[b"SET", &filler[2], b"back"], OK).add(&[b"GET", &filler[2]], &bulk(b"back"));
    for key in k[..=nt].iter().step_by(7) {
        s.add(&[b"GET", key], NIL);
    }
    for key in k[nt + 1..].iter().step_by(11) {
        s.add(&[b"GET", key], &bulk(&page_value(key)));
    }
    s.add(&[b"DBSIZE"], &int(left as usize + 1));
    s.run("after the cleanup");
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// The shape of the tests below on core `c`: a bottom table of nearly the target size, and above it a table with
/// tombstones for `nd` of its keys (worth a cleanup: more than one in `lsm::CLEANUP_DELETES` of its entries), with
/// what `more` writes (given the bottom table's other keys) and a plain value. Returns the bottom table's keys.
fn bottom_and_deletes(c: usize, tag: &str, more: impl FnOnce(&[Vec<u8>])) -> (Vec<Vec<u8>>, usize) {
    let cfg = ::lsm::LevelConfig::for_area(lsm_info(c).area_pages);
    let n = cfg.target_table_pages as usize - 20;
    let nd = n / ::lsm::CLEANUP_DELETES as usize + 1;
    let k = bottom_table(c, n, tag);
    del_each(&k[..nd], "DEL");
    more(&k[nd..]);
    expect(&cmd(&[b"SET", &keys_of(c, 1, &format!("{tag}-plain"))[0], b"plain"]), OK, "SET");
    flush_to_tables(&[c]);
    (k, nd)
}

/// No wasted pass: a shadow-mode cleanup ran against a table above the bottom level while that table's values had
/// not expired; the clock passes their expiry, the compactor looks, and no second cleanup begins (the bottom copies
/// those values shadowed are gone already). The control, so that the look provably leads to a cleanup when one is
/// worth it: a table that came in after the pass, whose values expire later, counts once they did.
#[test_case]
fn expiry_no_second_cleanup_for_a_table_whose_entries_expire_after_a_pass_ran_against_it() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let base = time::wall::wall_ms();
    let (at, later) = (base + HOUR, base + 2 * HOUR);
    let (ne, nc) = (30usize, 30usize);
    // Above the bottom table: the tombstones, and values of `ne` more of its keys that expire at `at`.
    let (k, nd) = bottom_and_deletes(c, "exp-twice", |rest| {
        let timed: Vec<(&[u8], &[u8], u64)> = rest[..ne].iter().map(|key| (key.as_slice(), &b"new"[..], at)).collect();
        put_timed(&timed);
    });
    let n = k.len();
    let second = &k[nd + ne..nd + ne + nc];
    // In the store that will wait while the core is full: values of `nc` other bottom keys that expire at `later`.
    let timed: Vec<(&[u8], &[u8], u64)> = second.iter().map(|key| (key.as_slice(), &b"newer"[..], later)).collect();
    put_timed(&timed);
    expect(&cmd(&[b"SET", &keys_of(c, 1, "exp-twice-wait")[0], b"plain"]), OK, "SET");
    leave_room_for_the_shadow_mode_only(c);
    let (before, i) = full_then_a_cleanup(c);
    let (n, nd, ne, nc) = (n as u64, nd as u64, ne as u64, nc as u64);
    assert_eq!((before.l0, before.entries, before.tombstones), (1, n + nd + ne + 1, nd), "{before:?}");
    // The shadow mode: the table above stays, the bottom lost the deleted keys and those under the newer values.
    assert_eq!((i.l0, i.entries, i.tombstones), (1, n + 1, nd), "not the shadow mode: {i:?}");
    assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 0, 0), "nothing had expired: {i:?}");
    assert_eq!((i.baseline.0.is_some(), i.baseline.1, i.cleaned), (true, 0, 1), "the pass flagged no table: {i:?}");
    // No timer for the flagged table's expiry (roadmap 8.2b-v): it is ahead, in the only table above the bottom
    // level, and changes nothing a cleanup counts.
    let parked = parked_after_a_wake(c);
    assert!(parked.disk_full && parked.cleaned == 1, "{parked:?}");
    assert_eq!((parked.next_expiry, parked.timer), (None, None), "a timer for a flagged table: {parked:?}");
    // The store that waited lands (before its values expire: a table of values, not of tombstones).
    let landed = the_waiting_store_lands(c);
    assert_eq!((landed.l0, landed.entries, landed.cleaned), (2, n + 1 + nc + 1, 1), "{landed:?}");
    // The control: the table that came in after the pass gets the timer, for its own expiry.
    let parked = parked_after_a_wake(c);
    assert_eq!((parked.next_expiry, parked.timer), (Some(later), Some(later)), "{parked:?}");
    assert_eq!(parked.stats.cleanups, i.stats.cleanups, "{parked:?}");

    advance_to(at);
    // The table the pass ran against now holds `ne` expired values, enough for a cleanup by their number. The
    // compactor looks: none begins.
    assert!(ne * ::lsm::CLEANUP_DELETES >= n - nd - ne, "the expired values alone would not be worth a cleanup");
    let looked = the_compactor_looks(c);
    assert_eq!(
        (looked.stats.cleanups, looked.stats.cleanup_steps, looked.stats.compactions),
        (i.stats.cleanups, i.stats.cleanup_steps, i.stats.compactions),
        "a second pass for the table the first one ran against: {looked:?}"
    );
    assert!(looked.disk_full && looked.cleaned == 1, "{looked:?}");
    // What the compactor judged by, at its cached time: all the deletes above the bottom level are worth a cleanup
    // (the tombstones and the expired values), and none of them is new.
    let (all, bottom) = looked.all_deletes;
    assert_eq!((all, bottom), (nd + ne, n - nd - ne), "{looked:?}");
    assert!(all * ::lsm::CLEANUP_DELETES >= bottom, "the look had nothing to refuse: {looked:?}");
    assert_eq!(looked.new_deletes, (0, bottom), "{looked:?}");

    // The control: the other table's values expire, and the same look begins a cleanup for them.
    advance_to(later);
    the_merge_mode_fits(c, 0, "the control's cleanup");
    assert_eq!(lsm_info(c).new_deletes, (nc, n - nd - ne), "the table that came in after the pass");
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, false);
    let j = wait_for(c, "the control's cleanup", |j| j.stats.cleanups_done > i.stats.cleanups_done && !j.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    assert_eq!(
        (j.stats.cleanups, j.stats.cleanup_steps, j.stats.cleanups_done),
        (i.stats.cleanups + 1, i.stats.cleanup_steps + 1, i.stats.cleanups_done + 1),
        "{j:?}"
    );
    // The merge mode this time (the first pass made its room): the tables above went, with their expired values, the
    // copies under them and the tombstones; their two plain values are in the bottom table.
    assert_eq!(
        (j.l0, j.entries, j.tombstones, j.cleaned),
        (0, n - nd - ne - nc + 2, 0, 0),
        "not the merge mode: {j:?}"
    );
    assert_eq!(drops_since(&i.stats, &j.stats), (0, ne + nc, 0, 0), "{j:?}");
    let mut s = Script::default();
    for key in k[..(nd + ne + nc) as usize].iter().step_by(5) {
        s.add(&[b"GET", key], NIL);
    }
    for key in k[(nd + ne + nc) as usize..].iter().step_by(29) {
        s.add(&[b"GET", key], &bulk(&page_value(key)));
    }
    s.run("after the cleanups");
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// A table flushed while a shadow-mode cleanup runs is among the tables the resumed pass runs over, but the ranges
/// done before the abandon never ran against it: the resumed pass's end flags only the table the pass began with.
/// The flushed table's deletes stay new (the bottom level still holds their keys, in the range done first), and
/// they begin the next cleanup, which drops them.
#[test_case]
fn expiry_a_table_flushed_during_an_abandoned_cleanup_is_not_flagged_at_its_resumed_end() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let cfg = ::lsm::LevelConfig::for_area(lsm_info(c).area_pages);
    // A bottom level of two tables or more: half as many keys again as a table holds.
    let n = cfg.target_table_pages as usize * 3 / 2;
    let mut k = keys_of(c, n, "exp-resume");
    for chunk in k.chunks(8) {
        let mut s = Script::default();
        for key in chunk {
            s.add(&[b"SET", key, &page_value(key)], OK);
        }
        s.run("SET");
    }
    flush_to_tables(&[c]);
    let i = force_compaction(c);
    assert!(i.l0 == 0 && i.tables >= 2 && i.entries == n as u64, "not two tables below L0: {i:?}");
    // In key order: the first keys lie in the first bottom table's range, the last in the last one's.
    k.sort();
    let each = ::lsm::CLEANUP_DELETES as usize;
    let (nd, nf) = (n / each + 2, n / each + 1);
    let (lo, hi) = (nd / 2, nd - nd / 2);
    assert!(lo + nf < n / 3, "the first deletes are not all in the first table's range");
    // The table the pass begins with: deletes in the first range and in the last one, and a plain value.
    del_each(&k[..lo], "DEL");
    del_each(&k[n - hi..], "DEL");
    expect(&cmd(&[b"SET", &keys_of(c, 1, "exp-resume-plain")[0], b"plain"]), OK, "SET");
    flush_to_tables(&[c]);
    // In the store that will wait while the core is full: more deletes in the first range, worth a cleanup alone.
    let during = &k[lo..lo + nf];
    del_each(during, "DEL");
    leave_room_for_the_shadow_mode_only(c);
    let before = lsm_info(c);
    assert_eq!((before.l0, before.tombstones, before.new_deletes.0), (1, nd as u64, nd as u64), "{before:?}");

    // Full, with the store waiting; the cleanup begins and waits before its first step.
    lsm::COMPACT_PAUSE[c].store(true, Ordering::SeqCst);
    lsm::TABLE_LIMIT[c].store(1, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(before.area_pages, Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    freeze(c);
    until(&mut [], &mut Shared::new(), "the cleanup to begin", |_| lsm::COMPACT_PAUSED[c].load(Ordering::SeqCst));
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    let begun = lsm_info(c);
    assert!(begun.compacting && begun.stats.cleanups == before.stats.cleanups + 1, "{begun:?}");
    // The store lands while the pass runs: a table above the bottom level that is not in the pass's snapshot.
    let landed = the_waiting_store_lands(c);
    assert_eq!((landed.l0, landed.tombstones), (2, (nd + nf) as u64), "{landed:?}");
    // The pass does its first range and is abandoned (as for want of room).
    lsm::CLEANUP_STOP_AFTER[c].store(1, Ordering::SeqCst);
    lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
    let cut = wait_for(c, "the cleanup's abandon", |i| {
        i.stats.compactions_refused > begun.stats.compactions_refused && !i.compacting
    });
    let s = &cut.stats;
    assert_eq!(
        (s.cleanups, s.cleanup_steps, s.cleanups_done),
        (before.stats.cleanups + 1, before.stats.cleanup_steps + 1, before.stats.cleanups_done),
        "{cut:?}"
    );
    assert_eq!((cut.baseline, cut.cleaned), ((None, 0), 0), "an abandoned pass flagged a table: {cut:?}");
    assert_eq!(cut.entries, (n - lo + nd + 1 + nf) as u64, "the first range lost the keys its table deletes: {cut:?}");

    // The compactor resumes it (the tables above are those of the abandon): it begins, and runs to its end.
    lsm::COMPACT_PAUSE[c].store(true, Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, false);
    until(&mut [], &mut Shared::new(), "the resumed cleanup to begin", |_| {
        lsm::COMPACT_PAUSED[c].load(Ordering::SeqCst)
    });
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
    let r =
        wait_for(c, "the resumed cleanup's end", |i| i.stats.cleanups_done > cut.stats.cleanups_done && !i.compacting);
    let s = &r.stats;
    // One more step: the ranges after the first (a pass started over would do the first again).
    assert_eq!(
        (s.cleanups, s.cleanup_steps, s.cleanups_done),
        (before.stats.cleanups + 2, before.stats.cleanup_steps + 2, before.stats.cleanups_done + 1),
        "not resumed: {r:?}"
    );
    // The table the pass began with is flagged; the one flushed meanwhile is not, and its deletes are new.
    assert_eq!((r.l0, r.tombstones, r.cleaned), (2, (nd + nf) as u64, 1), "{r:?}");
    assert_eq!((r.baseline.0.is_some(), r.baseline.1), (true, 0), "{r:?}");
    let bottom = (n - nd) as u64;
    assert_eq!((r.all_deletes, r.new_deletes), (((nd + nf) as u64, bottom), (nf as u64, bottom)), "{r:?}");
    // They are: the bottom level still holds every key the flushed table deletes.
    assert_eq!(r.entries, bottom + (nd + 1 + nf) as u64, "{r:?}");
    assert!(nf as u64 * ::lsm::CLEANUP_DELETES >= bottom, "the flushed table's deletes are not worth a cleanup");

    // The next look begins the cleanup they are worth (the merge mode: the pass made its room).
    the_merge_mode_fits(c, 0, "the next cleanup");
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, false);
    let j = wait_for(c, "the next cleanup", |j| j.stats.cleanups_done > r.stats.cleanups_done && !j.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    assert_eq!((j.stats.cleanups, j.stats.cleanups_done), (r.stats.cleanups + 1, r.stats.cleanups_done + 1), "{j:?}");
    assert_eq!((j.l0, j.tombstones, j.cleaned), (0, 0, 0), "not the merge mode: {j:?}");
    assert_eq!(j.entries, bottom - nf as u64 + 1, "the flushed table's deletes dropped nothing: {j:?}");
    let mut s = Script::default();
    for key in k[..lo + nf].iter().step_by(5).chain(k[n - hi..].iter().step_by(5)) {
        s.add(&[b"GET", key], NIL);
    }
    for key in k[lo + nf..n - hi].iter().step_by(37) {
        s.add(&[b"GET", key], &bulk(&page_value(key)));
    }
    s.run("after the cleanups");
    lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// A FLUSHALL forgets what cleanups ran against: nothing is flagged after it, and the tables that come next count
/// in full (their deletes are worth a cleanup, which runs).
#[test_case]
fn expiry_a_flushall_forgets_what_a_cleanup_ran_against() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let (_, nd) = bottom_and_deletes(c, "exp-forget", |_| {});
    expect(&cmd(&[b"SET", &keys_of(c, 1, "exp-forget-wait")[0], b"plain"]), OK, "SET");
    leave_room_for_the_shadow_mode_only(c);
    let (_, i) = full_then_a_cleanup(c);
    assert_eq!((i.l0, i.tombstones), (1, nd as u64), "not the shadow mode: {i:?}");
    assert_eq!((i.baseline.0.is_some(), i.baseline.1, i.cleaned), (true, 0, 1), "the pass flagged no table: {i:?}");

    lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    expect(&cmd(&[b"FLUSHALL"]), OK, "FLUSHALL");
    let gone = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables && i.frozen == 0 && !i.flushing);
    assert_eq!((gone.baseline, gone.cleaned), ((None, 0), 0), "the removal left a baseline: {gone:?}");
    assert!(!gone.disk_full && gone.stats.removals == i.stats.removals + 1, "{gone:?}");

    // The next tables: a bottom table and deletes above it, on a core that is full again (a freeze size that leaves
    // the merge mode its room).
    run_on(c, freeze_at_here, 16 << 20).expect("run_on");
    let n = 64usize;
    let nd = n / ::lsm::CLEANUP_DELETES as usize + 1;
    let k = bottom_table(c, n, "exp-forget-next");
    del_each(&k[..nd], "DEL");
    flush_to_tables(&[c]);
    expect(&cmd(&[b"SET", &keys_of(c, 1, "exp-forget-wait2")[0], b"plain"]), OK, "SET");
    let (before, j) = full_then_a_cleanup(c);
    assert_eq!((before.baseline, before.cleaned, before.tombstones), ((None, 0), 0, nd as u64), "{before:?}");
    // The merge mode (the area has room): the deleted keys are gone, with the table above.
    assert_eq!((j.l0, j.entries, j.tombstones), (0, (n - nd) as u64, 0), "{j:?}");
    lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// Without any expiry a cleanup's worth is what it was with a count of tombstones as the baseline: after a
/// shadow-mode cleanup, a few more deletes (fewer than one in `lsm::CLEANUP_DELETES` of the bottom level's entries)
/// begin none, although the tombstones above the bottom level together would; the DEL that makes the new ones
/// worth it freezes its store, and its flush is followed by the next cleanup. The counters step by one each time.
#[test_case]
fn expiry_without_expiries_only_new_deletes_are_worth_the_next_cleanup() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let few = 2usize;
    let (k, nd) = bottom_and_deletes(c, "exp-plain", |_| {});
    let n = k.len();
    // In the store that will wait while the core is full: a few more deletes.
    del_each(&k[nd..nd + few], "DEL");
    leave_room_for_the_shadow_mode_only(c);
    let (before, i) = full_then_a_cleanup(c);
    assert_eq!((before.l0, before.tombstones), (1, nd as u64), "{before:?}");
    let bottom = (n - nd) as u64;
    assert_eq!((i.l0, i.entries, i.tombstones, i.cleaned), (1, bottom + nd as u64 + 1, nd as u64, 1), "{i:?}");
    assert_eq!(drops_since(&before.stats, &i.stats), (0, 0, 0, 0), "{i:?}");

    // The few land: with the first table's tombstones they would be worth a cleanup, alone they are not.
    let landed = the_waiting_store_lands(c);
    assert_eq!((landed.l0, landed.tombstones), (2, (nd + few) as u64), "{landed:?}");
    let each = ::lsm::CLEANUP_DELETES;
    assert!((few as u64) * each < bottom && (nd + few) as u64 * each >= bottom, "the test's numbers show nothing");
    let looked = the_compactor_looks(c);
    assert_eq!(
        (looked.stats.cleanups, looked.stats.cleanup_steps, looked.stats.compactions, looked.stats.freezes),
        (i.stats.cleanups, i.stats.cleanup_steps, i.stats.compactions, landed.stats.freezes),
        "a cleanup for deletes one already ran against: {looked:?}"
    );

    // More deletes, one at a time: none freezes its store until the new ones (the few, and those in the store) are
    // worth a cleanup; then the store freezes, its flush lands and the cleanup follows.
    let need = (bottom.div_ceil(each) as usize).saturating_sub(few);
    assert!(need >= 4 && nd + few + need + 1 < n, "{need} more deletes needed");
    // The cleanup that follows takes the merge mode, also once the store of those deletes is a small table.
    the_merge_mode_fits(c, 32, "the next cleanup");
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    for (j, key) in k[nd + few..nd + few + need + 1].iter().enumerate() {
        expect(&cmd(&[b"DEL", key]), &int(1), "DEL while full");
        let now = lsm_info(c);
        // The DEL that finds `need` deletes in its store freezes it before it is applied.
        assert_eq!(now.stats.freezes > looked.stats.freezes, j >= need, "DEL {j} of {need}: {now:?}");
    }
    let j = wait_for(c, "the next cleanup", |j| j.stats.cleanups_done > i.stats.cleanups_done && !j.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    assert_eq!(
        (j.stats.cleanups, j.stats.cleanup_steps, j.stats.cleanups_done, j.stats.freezes),
        (i.stats.cleanups + 1, i.stats.cleanup_steps + 1, i.stats.cleanups_done + 1, looked.stats.freezes + 1),
        "{j:?}"
    );
    // The merge mode this time (the first pass made its room): the tables above went with every key they deleted;
    // their one plain value is in the bottom table.
    assert_eq!((j.l0, j.tombstones, j.cleaned), (0, 0, 0), "not the merge mode: {j:?}");
    assert_eq!(j.entries, bottom - (few + need) as u64 + 1, "{j:?}");
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

// ---------------------------------------------------------------------------------------------------------------------
// Compactor timer (roadmap 8.2b-v): on a full core an expiry that passes is looked at with no other event

/// Entries of the bottom table of [`full_with_timed`].
const TIMER_BOTTOM: usize = 120;
/// Expired values that are worth a cleanup of it by themselves, and that free enough to end the full state.
const TIMER_MANY: usize = 48;
/// Expired values that are not worth one.
const TIMER_FEW: usize = 3;

/// Waits (reactor passes on this core) until `ok(core c's state)`, `secs` seconds at most; that state.
fn wait_secs(c: usize, what: &str, secs: u64, ok: impl Fn(&lsm::LsmInfo) -> bool) -> lsm::LsmInfo {
    let deadline = time::now() + Duration::from_secs(secs);
    loop {
        let i = lsm_info(c);
        if ok(&i) {
            return i;
        }
        assert!(time::now() < deadline, "CPU {c}: no {what} after {secs} s: {i:?}");
        reactor::block_on(YieldNow(false));
    }
}

fn timers_here(_: usize) -> u64 {
    reactor::timers_armed() as u64
}

/// The timers armed in core `c`'s reactor (its timer heap: every `Sleep` polled and not yet done or dropped).
fn timers_on(c: usize) -> u64 {
    if c == get_cpu_id() { timers_here(0) } else { run_on(c, timers_here, 0).expect("run_on") }
}

fn timer_interrupts_here(_: usize) -> u64 {
    // SAFETY: called on a core past `per_cpu_init` (the boot CPU in a test, an AP serving a call).
    unsafe { crate::cpu::per_cpu::get_cpu_info() }.timer_interrupts.load(Ordering::Relaxed)
}

fn break_here(_: usize) -> u64 {
    lsm::break_here();
    0
}

/// Lets every core run for `ms` milliseconds (a wait after which a test asserts that nothing happened).
fn settle(ms: u64) {
    let end = time::now() + Duration::from_millis(ms);
    until(&mut [], &mut Shared::new(), "time to pass", |_| time::now() >= end);
}

/// Core `c` full, with nothing in memory, the compactor held: a bottom table of [`TIMER_BOTTOM`] keys and above it
/// one table per `(count, expiry)` of `groups` with newer values of `count` of those keys (the next ones each
/// time), all with that expiry, then `plain` tables of one plain value each; no tombstone anywhere. The floor of
/// the full state is the free pages before the last table: the state ends once a cleanup frees more than a flush's
/// pages. With `looks`, the compactor looked once and found nothing to do (its timer is armed, the compactor held
/// again). Returns the bottom table's keys and the state.
fn full_with_timed(
    c: usize,
    tag: &str,
    groups: &[(usize, u64)],
    plain: usize,
    looks: bool,
) -> (Vec<Vec<u8>>, lsm::LsmInfo) {
    assert!(plain >= 1, "the last table makes the core full");
    let k = bottom_table(c, TIMER_BOTTOM, tag);
    let filler = keys_of(c, groups.len() + plain + 1, &format!("{tag}-filler"));
    let (mut from, mut f) = (0, 0);
    for &(count, at) in groups {
        let timed: Vec<(&[u8], &[u8], u64)> =
            k[from..from + count].iter().map(|key| (key.as_slice(), &b"new"[..], at)).collect();
        put_timed(&timed);
        from += count;
        expect(&cmd(&[b"SET", &filler[f], b"plain"]), OK, "SET");
        f += 1;
        flush_to_tables(&[c]);
    }
    for _ in 1..plain {
        expect(&cmd(&[b"SET", &filler[f], b"plain"]), OK, "SET");
        f += 1;
        flush_to_tables(&[c]);
    }
    // Full from the next commit on: the floor is the free pages now.
    run_on(c, freeze_at_here, SMALL).expect("run_on");
    let i = lsm_info(c);
    assert_eq!((i.l0, i.tombstones), (groups.len() + plain - 1, 0), "{i:?}");
    lsm::FLOOR_PAGES[c].store(i.area_pages - i.used_pages + 1, Ordering::SeqCst);
    expect(&cmd(&[b"SET", &filler[f], b"plain"]), OK, "SET");
    freeze(c);
    let full = wait_for(c, "a full core", |i| i.frozen == 0 && !i.flushing && i.disk_full);
    assert_eq!(full.stats.disk_fulls, i.stats.disk_fulls + 1, "{full:?}");
    expect(&cmd(&[b"SET", &filler[f + 1], b"x"]), DISK_FULL, "SET while full");
    // Held: the compactor has no timer, whatever expiry is ahead.
    assert_eq!(full.timer, None, "a timer while the compactor is held: {full:?}");
    if !looks {
        return (k, full);
    }
    let timers = timers_on(c);
    let looked = the_compactor_looks(c);
    // The timer is one entry of the core's timer heap, and only there when the compactor holds one.
    assert_eq!(timers_on(c), timers + u64::from(looked.timer.is_some()), "the core's timer heap: {looked:?}");
    let s = &looked.stats;
    assert_eq!(
        (s.cleanups, s.compactions, s.compactions_refused, s.expiry_wakes),
        (full.stats.cleanups, full.stats.compactions, full.stats.compactions_refused, full.stats.expiry_wakes),
        "the look began something: {looked:?}"
    );
    assert!(looked.disk_full, "{looked:?}");
    (k, looked)
}

/// Lets core `c`'s compactor go and wakes it, and nothing else (no flag set): its state once it looked and parked.
/// The compactor is held again (its timer stays as it is).
fn parked_after_a_wake(c: usize) -> lsm::LsmInfo {
    let polls = lsm::COMPACT_POLLS[c].load(Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    wake_compactor(c);
    until(&mut [], &mut Shared::new(), "the compactor to look", |_| {
        lsm::COMPACT_POLLS[c].load(Ordering::SeqCst) > polls
    });
    let i = wait_for(c, "the compactor to park", |i| !i.compacting);
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    i
}

/// Moves the clock to `margin` ms before `at`, lets core `c`'s compactor go and wakes it (nothing else: no flag is
/// set). `Some`: its state with the timer armed for `at` while the clock is still before `at` (the counters to
/// compare with are these). `None`: the clock passed `at` first (a slow machine): the test starts over with a
/// larger margin.
fn armed_before(c: usize, at: u64, margin: u64) -> Option<lsm::LsmInfo> {
    advance_to(at - margin);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    wake_compactor(c);
    let i = wait_for(c, "the compactor's timer", |i| i.timer == Some(at) || time::wall::wall_ms() >= at);
    if time::wall::wall_ms() >= at {
        return None;
    }
    assert_eq!(i.timer, Some(at), "{i:?}");
    assert!(i.disk_full && !i.compacting && i.looked_at < at, "{i:?}");
    Some(i)
}

/// Runs `scenario` in a session of its own with the compactions held, given the time the clock is put before an
/// expiry (ms); `false` from it (the clock passed the expiry before the timer was seen armed, [`armed_before`]):
/// again from the start with four times the margin, three times at most.
fn with_margin(what: &str, scenario: impl Fn(u64) -> bool) {
    for margin in [1_000u64, 4_000, 16_000] {
        let _s = Session::start();
        hold_compactions();
        if scenario(margin) {
            for c in 0..cpu_count() {
                lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
            }
            wait_quiet(&mut [], &mut Shared::new());
            return;
        }
        info!("    {what}: the clock passed the expiry {margin} ms ahead before the timer was seen armed: again");
    }
    panic!("{what}: the timer was never seen armed before its expiry");
}

/// The cleanup that the `TIMER_MANY` expired values of [`full_with_timed`] are worth ran on core `c` and ended the
/// full state: writes are accepted, the expired keys read as absent, the others as they were.
fn the_cleanup_ended_the_full_state(c: usize, k: &[Vec<u8>], gone: usize, before: &lsm::LsmInfo, i: &lsm::LsmInfo) {
    let s = &i.stats;
    assert_eq!(
        (s.cleanups, s.cleanups_done, s.compactions_stale),
        (before.stats.cleanups + 1, before.stats.cleanups_done + 1, before.stats.compactions_stale),
        "{i:?}"
    );
    assert_eq!(drops_since(&before.stats, s), (0, gone as u64, 0, 0), "{i:?}");
    assert!(!i.disk_full && !i.broken, "the cleanup's room did not end the full state: {i:?}");
    let back = keys_of(c, 1, "exp-timer-back");
    let mut s = Script::default();
    s.add(&[b"SET", &back[0], b"back"], OK).add(&[b"GET", &back[0]], &bulk(b"back"));
    for key in k[..gone].iter().step_by(7) {
        s.add(&[b"GET", key], NIL);
    }
    for key in k[gone..].iter().step_by(11) {
        s.add(&[b"GET", key], &bulk(&page_value(key)));
    }
    s.run("after the cleanup");
}

/// On core `c`, full and idle: a table's entries expire and nothing else happens. The timer looks, the cleanup
/// runs, writes are accepted again.
fn a_timer_ends_the_full_state(c: usize, margin: u64) -> bool {
    let at = time::wall::wall_ms() + HOUR;
    let (k, _) = full_with_timed(c, "exp-timer-idle", &[(TIMER_MANY, at)], 1, true);
    // The cleanup will wait before its first step, to be looked at.
    lsm::COMPACT_PAUSE[c].store(true, Ordering::SeqCst);
    let Some(armed) = armed_before(c, at, margin) else { return false };
    let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
    let timers = timers_on(c);
    if c != get_cpu_id() {
        let fired = run_on(c, timer_interrupts_here, 0).expect("run_on");
        // Nothing touches the core from here on: it sleeps, and only its timer can end that. It has to be seen
        // asleep while half the margin is still ahead (a slow machine: again with a larger one), so that the halt
        // counted below is one the expiry ended.
        while !reactor::is_sleeping(c) {
            if time::wall::wall_ms() + margin / 2 >= at {
                return false;
            }
            core::hint::spin_loop();
        }
        let halts = reactor::halts(c);
        if time::wall::wall_ms() + margin / 2 >= at {
            return false;
        }
        assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs, "core {c}: an attempt before the expiry");
        let late = time::now() + Duration::from_millis(margin + 20_000);
        while lsm::COMPACT_RUNS[c].load(Ordering::SeqCst) == runs {
            assert!(time::now() < late, "core {c}: the compactor never looked after the expiry");
            core::hint::spin_loop();
        }
        assert!(time::wall::wall_ms() >= at, "core {c}: the compactor ran before the expiry");
        assert!(reactor::halts(c) > halts, "core {c} was not asleep when its timer fired");
        let fired = run_on(c, timer_interrupts_here, 0).expect("run_on") - fired;
        assert!(fired >= 1, "core {c}: no LAPIC timer interrupt between the arming and the look");
    }
    // While the cleanup runs the compactor holds no timer: the one that fired went when the look let it go.
    let begun = wait_secs(c, "the cleanup by the timer to begin", margin / 1000 + 20, |i| {
        i.compacting && lsm::COMPACT_PAUSED[c].load(Ordering::SeqCst)
    });
    assert_eq!(begun.stats.cleanups, armed.stats.cleanups + 1, "not a cleanup: {begun:?}");
    assert_eq!((begun.timer, timers_on(c)), (None, timers - 1), "a timer kept while the cleanup runs: {begun:?}");
    lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
    let i = wait_secs(c, "the cleanup by the timer", 20, |i| {
        i.stats.cleanups_done > armed.stats.cleanups_done && !i.compacting
    });
    assert!(time::wall::wall_ms() >= at && i.looked_at >= at, "a cleanup before the expiry: {i:?}");
    assert_eq!(i.stats.expiry_wakes, armed.stats.expiry_wakes + 1, "{i:?}");
    assert!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst) > runs);
    the_cleanup_ended_the_full_state(c, &k, TIMER_MANY, &armed, &i);
    // Not full: no timer, and none left in the core's timer heap.
    let parked = parked_after_a_wake(c);
    assert_eq!(parked.timer, None, "a timer on a core that is not full: {parked:?}");
    assert_eq!(timers_on(c), timers - 1, "the timer's entry stayed in the core's timer heap: {parked:?}");
    true
}

/// A full core on which nothing happens gets room again when a table's entries expire: its compactor's timer looks
/// at the expiry, finds the cleanup worth it and runs it. On an AP, which sleeps in its run loop meanwhile (only its
/// LAPIC timer ends that).
#[test_case]
fn expiry_a_timer_ends_the_full_state_of_an_idle_ap() {
    let c = (get_cpu_id() + 1) % cpu_count();
    assert_ne!(c, get_cpu_id(), "no AP");
    with_margin("an idle AP", |margin| a_timer_ends_the_full_state(c, margin));
}

/// The same on the boot CPU, whose tasks run in `block_on`'s passes.
#[test_case]
fn expiry_a_timer_ends_the_full_state_of_the_boot_cpu() {
    with_margin("the boot CPU", |margin| a_timer_ends_the_full_state(get_cpu_id(), margin));
}

/// Expired values and the deletes in the active store are worth a cleanup only together: when the expiry passes the
/// timer's look counts the active store's entries (no store waits), the compactor freezes it, its flush lands and
/// the cleanup follows. Neither half alone is worth one (asserted from the engine's numbers).
#[test_case]
fn expiry_a_timer_counts_the_deletes_in_the_active_store() {
    with_margin("deletes in the active store", |margin| {
        let c = get_cpu_id();
        let (some, dels) = (5usize, 3usize);
        let at = time::wall::wall_ms() + HOUR;
        let (k, _) = full_with_timed(c, "exp-timer-dels", &[(some, at)], 1, true);
        let deleted = &k[TIMER_BOTTOM - dels..];
        del_each(deleted, "DEL while full");
        let each = ::lsm::CLEANUP_DELETES as usize;
        assert!(some * each < TIMER_BOTTOM && dels * each < TIMER_BOTTOM && (some + dels) * each >= TIMER_BOTTOM);
        let Some(armed) = armed_before(c, at, margin) else { return false };
        assert_eq!((armed.frozen, armed.new_deletes), (0, (0, TIMER_BOTTOM as u64)), "{armed:?}");
        let i = wait_secs(c, "the cleanup by the timer", margin / 1000 + 20, |i| {
            i.stats.cleanups_done > armed.stats.cleanups_done && !i.compacting && i.frozen == 0
        });
        let (s, b) = (&i.stats, &armed.stats);
        assert_eq!(
            (s.expiry_wakes, s.freezes, s.flushes, s.cleanups, s.cleanups_done),
            (b.expiry_wakes + 1, b.freezes + 1, b.flushes + 1, b.cleanups + 1, b.cleanups_done + 1),
            "{i:?}"
        );
        assert_eq!(drops_since(b, s), (0, some as u64, 0, 0), "{i:?}");
        // The merge mode: everything above went into the bottom table, less the expired and the deleted keys.
        assert_eq!((i.l0, i.tombstones), (0, 0), "{i:?}");
        let mut s = Script::default();
        for key in k[..some].iter().chain(deleted) {
            s.add(&[b"GET", key], NIL);
        }
        s.add(&[b"GET", &k[some]], &bulk(&page_value(&k[some])));
        s.run("after the cleanup");
        true
    });
}

/// Two expiries: the first makes no cleanup worth it. The timer's look at it attempts nothing (no `compact_one`,
/// nothing refused) and arms for the second; at the second the cleanup runs, once.
#[test_case]
fn expiry_a_timer_attempts_nothing_at_an_expiry_that_is_not_worth_a_cleanup() {
    with_margin("two expiries", |margin| {
        let c = get_cpu_id();
        let base = time::wall::wall_ms();
        let (first, second) = (base + HOUR, base + 2 * HOUR);
        let (k, _) = full_with_timed(c, "exp-timer-two", &[(TIMER_FEW, first), (TIMER_MANY, second)], 1, true);
        assert!(TIMER_FEW as u64 * ::lsm::CLEANUP_DELETES < TIMER_BOTTOM as u64);
        let Some(armed) = armed_before(c, first, margin) else { return false };
        let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
        // The first expiry passes: looked at, and the timer stands at the second.
        let i = wait_secs(c, "the look at the first expiry", margin / 1000 + 20, |i| i.looked_at >= first);
        assert!(time::wall::wall_ms() >= first, "{i:?}");
        settle(100);
        let i = lsm_info(c);
        assert_eq!(i.timer, Some(second), "{i:?}");
        assert_eq!(i.new_deletes.0, TIMER_FEW as u64, "the first table's entries count: {i:?}");
        assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs, "an attempt for an expiry not worth one");
        assert_eq!(i.stats, armed.stats, "{i:?}");
        assert!(i.disk_full, "{i:?}");
        // The second: one cleanup.
        let Some(armed) = armed_before(c, second, margin) else { return false };
        assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs, "the wake attempted something");
        let i = wait_secs(c, "the cleanup at the second expiry", margin / 1000 + 20, |i| {
            i.stats.cleanups_done > armed.stats.cleanups_done && !i.compacting
        });
        assert_eq!(i.stats.expiry_wakes, armed.stats.expiry_wakes + 1, "{i:?}");
        the_cleanup_ended_the_full_state(c, &k, TIMER_FEW + TIMER_MANY, &armed, &i);
        true
    });
}

/// The cleanup the expiry is worth finds no room: exactly one attempt, then nothing until the next expiry (no spin,
/// nothing refused again), whose look tries once more.
#[test_case]
fn expiry_a_timer_tries_once_when_its_cleanup_is_refused_for_room() {
    with_margin("refused for room", |margin| {
        let c = get_cpu_id();
        let base = time::wall::wall_ms();
        let (first, second) = (base + HOUR, base + 2 * HOUR);
        let (k, _) = full_with_timed(c, "exp-timer-room", &[(TIMER_MANY, first), (TIMER_FEW, second)], 1, true);
        lsm::COMPACT_NOSPACE[c].store(true, Ordering::SeqCst);
        let Some(armed) = armed_before(c, first, margin) else { return false };
        let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
        let i = wait_secs(c, "the attempt at the first expiry", margin / 1000 + 20, |i| {
            i.stats.compactions_refused > armed.stats.compactions_refused
        });
        assert!(time::wall::wall_ms() >= first && i.looked_at >= first, "{i:?}");
        settle(300);
        let i = lsm_info(c);
        let (s, b) = (&i.stats, &armed.stats);
        assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs + 1, "not one attempt: {i:?}");
        assert_eq!(
            (s.expiry_wakes, s.compactions_refused, s.cleanups, s.compactions),
            (b.expiry_wakes + 1, b.compactions_refused + 1, b.cleanups, b.compactions),
            "{i:?}"
        );
        assert!(i.disk_full && i.timer == Some(second), "{i:?}");
        // Room again (the hook off, which wakes nobody): nothing until the next expiry, then the cleanup.
        lsm::COMPACT_NOSPACE[c].store(false, Ordering::SeqCst);
        let Some(armed) = armed_before(c, second, margin) else { return false };
        assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs + 1, "the wake attempted something");
        let i = wait_secs(c, "the cleanup at the second expiry", margin / 1000 + 20, |i| {
            i.stats.cleanups_done > armed.stats.cleanups_done && !i.compacting
        });
        assert_eq!(i.stats.expiry_wakes, armed.stats.expiry_wakes + 1, "{i:?}");
        the_cleanup_ended_the_full_state(c, &k, TIMER_MANY + TIMER_FEW, &armed, &i);
        true
    });
}

/// An attempt that a change event began after an expiry passed (the compactor was not parked on its timer) has
/// looked at that expiry: refused for room, it is not tried again by time.
#[test_case]
fn expiry_an_attempt_by_a_change_event_has_looked_at_the_expiries_that_passed() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let (_, full) = full_with_timed(c, "exp-timer-event", &[(TIMER_MANY, at)], 1, true);
    assert!(full.looked_at < at, "{full:?}");
    advance_to(at);
    lsm::COMPACT_NOSPACE[c].store(true, Ordering::SeqCst);
    let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, false);
    let i = wait_for(c, "the attempt", |i| i.stats.compactions_refused > full.stats.compactions_refused);
    assert!(i.looked_at >= at, "{i:?}");
    settle(300);
    let i = lsm_info(c);
    assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs + 1, "the expiry was tried again by time: {i:?}");
    assert_eq!(
        (i.stats.compactions_refused, i.stats.expiry_wakes),
        (full.stats.compactions_refused + 1, full.stats.expiry_wakes),
        "{i:?}"
    );
    assert_eq!((i.next_expiry, i.timer), (None, None), "{i:?}");
    assert!(i.disk_full && i.new_deletes.0 == TIMER_MANY as u64, "the attempt had a cleanup to try: {i:?}");
    lsm::COMPACT_NOSPACE[c].store(false, Ordering::SeqCst);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// An expiry the clock can never show (`u64::MAX` ms) is the next one for the engine and gets no timer: nothing
/// to arm, and the core is left alone.
#[test_case]
fn expiry_an_expiry_the_clock_never_reaches_arms_no_timer() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let (_, full) = full_with_timed(c, "exp-timer-never", &[(TIMER_MANY, u64::MAX)], 1, true);
    let (timers, arms) = (timers_on(c), lsm::COMPACT_ARMS[c].load(Ordering::SeqCst));
    let i = parked_after_a_wake(c);
    assert_eq!((i.next_expiry, i.timer), (Some(u64::MAX), None), "{i:?}");
    assert_eq!(timers_on(c), timers, "a timer was armed for an expiry that never comes");
    assert_eq!(lsm::COMPACT_ARMS[c].load(Ordering::SeqCst), arms, "a `Sleep` for an expiry that never comes");
    assert_eq!(i.stats, full.stats, "{i:?}");
    assert!(i.disk_full, "{i:?}");
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// When there is no timer: on a core that is not full (nothing is refused; the next flush looks), while the
/// compactor may not run (the tests' hold), and after a FLUSHALL (armed before it: no attempt, and no timer once the
/// tables are gone). The control in between: full and able, the timer stands at the expiry.
#[test_case]
fn expiry_no_timer_on_a_core_that_is_not_full_or_held_or_emptied() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let k = bottom_table(c, TIMER_BOTTOM, "exp-timer-none");
    let filler = keys_of(c, 3, "exp-timer-none-filler");
    let timed: Vec<(&[u8], &[u8], u64)> = k[..TIMER_MANY].iter().map(|key| (key.as_slice(), &b"new"[..], at)).collect();
    put_timed(&timed);
    expect(&cmd(&[b"SET", &filler[0], b"plain"]), OK, "SET");
    flush_to_tables(&[c]);
    // Not full: the expiry is the engine's next one, and no timer is armed for it.
    let i = parked_after_a_wake(c);
    assert!(!i.disk_full, "{i:?}");
    assert_eq!((i.next_expiry, i.timer), (Some(at), None), "a timer on a core that is not full: {i:?}");
    // Full, the compactor held: polled by the change (the core became full), still no timer.
    run_on(c, freeze_at_here, SMALL).expect("run_on");
    let i = lsm_info(c);
    lsm::FLOOR_PAGES[c].store(i.area_pages - i.used_pages + 1, Ordering::SeqCst);
    let polls = lsm::COMPACT_POLLS[c].load(Ordering::SeqCst);
    expect(&cmd(&[b"SET", &filler[1], b"plain"]), OK, "SET");
    freeze(c);
    let full = wait_for(c, "a full core", |i| i.frozen == 0 && !i.flushing && i.disk_full);
    until(&mut [], &mut Shared::new(), "the compactor's poll", |_| {
        lsm::COMPACT_POLLS[c].load(Ordering::SeqCst) > polls
    });
    let held = lsm_info(c);
    assert_eq!((held.next_expiry, held.timer), (Some(at), None), "a timer while the compactor is held: {held:?}");
    let (timers, arms) = (timers_on(c), lsm::COMPACT_ARMS[c].load(Ordering::SeqCst));
    // Let go and woken: armed, one entry in the core's timer heap.
    let armed = parked_after_a_wake(c);
    assert_eq!((armed.next_expiry, armed.timer), (Some(at), Some(at)), "{armed:?}");
    assert!(armed.disk_full && armed.stats.expiry_wakes == full.stats.expiry_wakes, "{armed:?}");
    assert_eq!((timers_on(c), lsm::COMPACT_ARMS[c].load(Ordering::SeqCst)), (timers + 1, arms + 1), "{armed:?}");
    // Woken again with nothing changed: the same `Sleep` stays (not made again, nothing added to the heap).
    for _ in 0..3 {
        let again = parked_after_a_wake(c);
        assert_eq!(again.timer, Some(at), "{again:?}");
        assert_eq!(
            (timers_on(c), lsm::COMPACT_ARMS[c].load(Ordering::SeqCst)),
            (timers + 1, arms + 1),
            "a wake with the deadline unchanged made another `Sleep`: {again:?}"
        );
    }
    // The clock is set (its deadline on the monotonic clock moves, the expiry does not): replaced, not added.
    advance_to(time::wall::wall_ms() + 1_000);
    let moved = parked_after_a_wake(c);
    assert_eq!(moved.timer, Some(at), "{moved:?}");
    assert_eq!(
        (timers_on(c), lsm::COMPACT_ARMS[c].load(Ordering::SeqCst)),
        (timers + 1, arms + 2),
        "the timer was not replaced when its deadline moved: {moved:?}"
    );
    // Held again and woken: the timer goes, out of the heap too.
    let polls = lsm::COMPACT_POLLS[c].load(Ordering::SeqCst);
    wake_compactor(c);
    until(&mut [], &mut Shared::new(), "the compactor's poll", |_| {
        lsm::COMPACT_POLLS[c].load(Ordering::SeqCst) > polls
    });
    let held = lsm_info(c);
    assert_eq!((held.next_expiry, held.timer), (Some(at), None), "a timer while the compactor is held: {held:?}");
    assert_eq!(timers_on(c), timers, "a held compactor's timer stayed in the core's timer heap: {held:?}");
    let armed = parked_after_a_wake(c);
    assert_eq!((armed.timer, timers_on(c)), (Some(at), timers + 1), "{armed:?}");
    // FLUSHALL (accepted while full): the removal's commit polls the compactor, which drops the timer.
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
    expect(&cmd(&[b"FLUSHALL"]), OK, "FLUSHALL");
    let gone = wait_for(c, "the table removal", |i| i.tables == 0 && !i.drop_tables && i.frozen == 0 && !i.flushing);
    settle(100);
    let gone = wait_for(c, "the compactor to park", |i| !i.compacting && i.stats.removals == gone.stats.removals);
    assert_eq!((gone.next_expiry, gone.timer), (None, None), "a timer after the tables went: {gone:?}");
    assert_eq!(timers_on(c), timers, "the timer's entry stayed in the core's timer heap after the FLUSHALL: {gone:?}");
    assert!(!gone.disk_full && gone.stats.removals == armed.stats.removals + 1, "{gone:?}");
    let (s, b) = (&gone.stats, &armed.stats);
    assert_eq!(
        (s.expiry_wakes, s.cleanups, s.compactions, s.compactions_refused, s.compactions_stale),
        (b.expiry_wakes, b.cleanups, b.compactions, b.compactions_refused, b.compactions_stale),
        "an attempt around the FLUSHALL: {gone:?}"
    );
    info!("    {} looks of the compactor around the FLUSHALL", lsm::COMPACT_RUNS[c].load(Ordering::SeqCst) - runs);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// An expiry that passes while a compaction runs is looked at after it: the compaction (a pick, not forced, begun
/// before the expiry) is abandoned for room and leaves the compactor waiting for a change; nothing changes, and the
/// look at the expiry, which that run's begin had not seen, starts the cleanup.
#[test_case]
fn expiry_an_expiry_that_passes_during_a_compaction_is_looked_at_after_it() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    // L0 at its trigger: the picker has a compaction without being forced.
    let l0 = ::lsm::LevelConfig::for_area(lsm_info(c).area_pages).l0_trigger;
    let (k, full) = full_with_timed(c, "exp-timer-during", &[(TIMER_MANY, at)], l0 - 1, false);
    assert_eq!(full.l0, l0, "{full:?}");
    // The pick begins and waits before its first step; its first read will find no room (taken once).
    lsm::COMPACT_PAUSE[c].store(true, Ordering::SeqCst);
    lsm::COMPACT_FAULT[c].store(lsm::FAULT_NOSPACE, Ordering::SeqCst);
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, false);
    until(&mut [], &mut Shared::new(), "a compaction to begin", |_| lsm::COMPACT_PAUSED[c].load(Ordering::SeqCst));
    let begun = lsm_info(c);
    assert!(begun.compacting && begun.stats.cleanups == full.stats.cleanups, "not a pick: {begun:?}");
    assert!(begun.looked_at > 0 && begun.looked_at < at, "{begun:?}");
    advance_to(at);
    lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
    let i = wait_for(c, "the cleanup after the compaction", |i| {
        i.stats.cleanups_done > begun.stats.cleanups_done && !i.compacting
    });
    let (s, b) = (&i.stats, &begun.stats);
    assert_eq!(
        (s.compactions_refused, s.compactions_stale, s.expiry_wakes),
        (b.compactions_refused + 1, b.compactions_stale, b.expiry_wakes + 1),
        "the pick was not abandoned for room, or the cleanup did not come from the look: {i:?}"
    );
    assert_eq!(lsm::COMPACT_FAULT[c].load(Ordering::SeqCst), lsm::FAULT_NONE, "the fault was not taken");
    the_cleanup_ended_the_full_state(c, &k, TIMER_MANY, &begun, &i);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
    wait_quiet(&mut [], &mut Shared::new());
}

/// On an AP, as a call (served at the start of a pass, right after the pass read the clock into the cached time):
/// puts the clock at the start of the millisecond before `arg` (Unix ms, still ahead) and this core's cached time
/// with it, then moves the clock, and only the clock, one more millisecond ahead, to `arg`; lets the compactor go
/// and wakes it. The compactor runs among the tasks of this same pass, whose cached time is the one returned: a
/// millisecond before the expiry `arg`, which the clock has reached.
fn wake_compactor_in_a_pass_before_here(arg: usize) -> u64 {
    let at = arg as u64 - 1;
    let tick = time::wall::wall_ms();
    assert!(tick < at, "the clock is already past {at}");
    while time::wall::wall_ms() == tick {
        core::hint::spin_loop();
    }
    time::wall::advance_for_test(at - time::wall::wall_ms());
    let cached = reactor::refresh_now();
    time::wall::advance_for_test(1);
    assert!(time::wall::wall_ms() > cached, "the clock is not ahead of the cached time");
    lsm::COMPACT_HOLD[get_cpu_id()].store(false, Ordering::SeqCst);
    lsm::wake_compactor_here();
    // More wakes of the parked compactor in this same pass, by a task that runs in turn with it.
    let more = PASS_WAKES.load(Ordering::SeqCst);
    if more > 0 {
        PASS_WOKE.store(0, Ordering::SeqCst);
        assert!(reactor::spawn(wake_compactor_often(more)).is_ok(), "no task slot");
    }
    cached
}

/// Wakes of the compactor that [`wake_compactor_in_a_pass_before_here`] adds within its pass; how many of them were
/// made in a pass whose cached time was before `PASS_AT` (the expiry).
static PASS_WAKES: AtomicU64 = AtomicU64::new(0);
static PASS_WOKE: AtomicU64 = AtomicU64::new(0);
static PASS_AT: AtomicU64 = AtomicU64::new(0);

/// Wakes this core's compactor `n` times, waking itself in between: polled again in the same pass each time (2 `n`
/// polls with the compactor's, under the pass's task budget), in turn with the compactor.
async fn wake_compactor_often(n: u64) {
    let mut left = n;
    core::future::poll_fn(|cx| {
        if left == 0 {
            return core::task::Poll::Ready(());
        }
        left -= 1;
        lsm::wake_compactor_here();
        PASS_WOKE.fetch_add(u64::from(reactor::now_ms() < PASS_AT.load(Ordering::SeqCst)), Ordering::SeqCst);
        cx.waker().wake_by_ref();
        core::task::Poll::Pending
    })
    .await;
}

/// The compactor is woken in a pass whose cached time is still a millisecond before the expiry while the clock has
/// reached it: its timer is due by the clock, its look (by the cached time) is not. It waits for the next pass, whose
/// cached time has the expiry, and looks then: one poll in the pass that woke it, not one per turn of that pass's
/// task budget (a self-wake is polled again in the same pass, each time with a walk over the tables).
#[test_case]
fn expiry_a_timer_due_before_the_cached_time_waits_for_the_next_pass() {
    a_timer_due_before_the_cached_time(0);
}

/// The same with more wakes of the compactor within that pass (a task that runs in turn with it wakes it each
/// time it parked): each costs the compactor one poll, which finds the timer due and the cached time behind again
/// and waits for the next pass again; still one look that goes, in the next pass, and one attempt. Fewer wakes than
/// the pauses a core queues (`next_turn`, 16: with more of them queued a pause wakes itself until the next pass).
#[test_case]
fn expiry_a_timer_due_before_the_cached_time_is_polled_once_per_wake_in_that_pass() {
    a_timer_due_before_the_cached_time(8);
}

fn a_timer_due_before_the_cached_time(more: u64) {
    const TRIES: usize = 4;
    let c = (get_cpu_id() + 1) % cpu_count();
    assert_ne!(c, 0, "the boot CPU serves no calls: its compactor would not run in the call's pass");
    for n in 0..TRIES {
        let _s = Session::start();
        hold_compactions();
        let at = time::wall::wall_ms() + HOUR;
        let (_, full) = full_with_timed(c, "exp-timer-pass", &[(TIMER_MANY, at)], 1, true);
        // The attempt is refused at once: the polls counted are the compactor's looks for work, not a cleanup's.
        lsm::COMPACT_NOSPACE[c].store(true, Ordering::SeqCst);
        let (polls, runs) = (lsm::COMPACT_POLLS[c].load(Ordering::SeqCst), lsm::COMPACT_RUNS[c].load(Ordering::SeqCst));
        PASS_AT.store(at, Ordering::SeqCst);
        PASS_WAKES.store(more, Ordering::SeqCst);
        let cached = run_on(c, wake_compactor_in_a_pass_before_here, at as usize).expect("run_on");
        PASS_WAKES.store(0, Ordering::SeqCst);
        wait_for(c, "the attempt", |i| i.stats.compactions_refused > full.stats.compactions_refused);
        settle(100);
        let polled = lsm::COMPACT_POLLS[c].load(Ordering::SeqCst) - polls;
        let i = lsm_info(c);
        assert_eq!(i.stats.expiry_wakes, full.stats.expiry_wakes + 1, "try {n}: the look did not start it: {i:?}");
        assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs + 1, "try {n}: not one attempt");
        // The pass that woke it, the next one (the look and the attempt), and the park after the refusal.
        let woke = if more > 0 { PASS_WOKE.load(Ordering::SeqCst) } else { 0 };
        assert!(
            polled <= 4 + more,
            "try {n}: {polled} polls of the compactor for one expiry (cached time {cached}, expiry {at}): it was \
             polled again within the pass"
        );
        lsm::COMPACT_NOSPACE[c].store(false, Ordering::SeqCst);
        lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
        wait_quiet(&mut [], &mut Shared::new());
        if cached == at - 1 && woke == more {
            info!(
                "    try {}: {polled} polls of the compactor around a timer due a millisecond before its pass's time",
                n + 1
            );
            assert!(
                polled >= 3 + more,
                "try {n}: {polled} polls: the pass that woke it ({more} more wakes) did not wait for the next one"
            );
            return;
        }
    }
    panic!("no call put the cached time a millisecond before the expiry in {TRIES} tries");
}

/// A broken engine holds no timer: the compactor of a full core, armed for an expiry, drops its timer when the
/// engine breaks (no flush or compaction runs any more, so nothing could use the look), and the expiry passes with
/// no look and no attempt.
#[test_case]
fn expiry_a_broken_engine_on_a_full_core_holds_no_timer() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let (_, full) = full_with_timed(c, "exp-timer-broken", &[(TIMER_MANY, at)], 1, true);
    let armed = parked_after_a_wake(c);
    assert_eq!((armed.next_expiry, armed.timer), (Some(at), Some(at)), "{armed:?}");
    let timers = timers_on(c);
    // The engine breaks (as after a failed write), which polls the compactor; it may run, were there a reason.
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    let (polls, runs) = (lsm::COMPACT_POLLS[c].load(Ordering::SeqCst), lsm::COMPACT_RUNS[c].load(Ordering::SeqCst));
    run_on(c, break_here, 0).expect("run_on");
    until(&mut [], &mut Shared::new(), "the compactor's poll", |_| {
        lsm::COMPACT_POLLS[c].load(Ordering::SeqCst) > polls
    });
    let broken = lsm_info(c);
    assert!(broken.broken && broken.disk_full, "{broken:?}");
    assert_eq!((broken.next_expiry, broken.timer), (Some(at), None), "a broken engine's timer: {broken:?}");
    assert_eq!(timers_on(c), timers - 1, "the timer's entry stayed in the core's timer heap: {broken:?}");
    // The expiry passes, the compactor is woken: no look that goes, no attempt, no timer.
    advance_to(at);
    wake_compactor(c);
    settle(100);
    let i = lsm_info(c);
    assert!(lsm::COMPACT_POLLS[c].load(Ordering::SeqCst) > polls + 1, "the wake did not poll the compactor");
    assert_eq!(lsm::COMPACT_RUNS[c].load(Ordering::SeqCst), runs, "an attempt on a broken engine: {i:?}");
    assert_eq!((i.stats.expiry_wakes, i.stats.cleanups), (full.stats.expiry_wakes, full.stats.cleanups), "{i:?}");
    assert_eq!((i.timer, timers_on(c)), (None, timers - 1), "{i:?}");
    // A restart: the engine works again (for the tests after this one the session ends anyway).
    lsm::COMPACT_HOLD[c].store(true, Ordering::SeqCst);
    restart(&[c]);
    assert!(!lsm_info(c).broken);
    lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
}

/// A core becomes full by the compactor's own run, with an expiry already passed: a forced compaction that finds no
/// room while a flush waits makes the core full (it began while the core was not full, where a cleanup is only the
/// fallback). The expiries that passed are news for the full core: the compactor looks once more (its last look is
/// forgotten at the transition), attempts once, and is quiet after that.
#[test_case]
fn expiry_a_core_made_full_by_the_compactor_looks_once_at_the_expiries_that_passed() {
    let _s = Session::start();
    hold_compactions();
    let c = get_cpu_id();
    let at = time::wall::wall_ms() + HOUR;
    let k = bottom_table(c, TIMER_BOTTOM, "exp-timer-fallback");
    let filler = keys_of(c, 2, "exp-timer-fallback-filler");
    let timed: Vec<(&[u8], &[u8], u64)> = k[..TIMER_MANY].iter().map(|key| (key.as_slice(), &b"new"[..], at)).collect();
    put_timed(&timed);
    expect(&cmd(&[b"SET", &filler[0], b"plain"]), OK, "SET");
    flush_to_tables(&[c]);
    // The compactor looked before the expiry (nothing to do), then the expiry passes.
    let looked = the_compactor_looks(c);
    assert!(!looked.disk_full && looked.looked_at > 0 && looked.looked_at < at, "{looked:?}");
    advance_to(at);
    // A store that waits for a flush which is refused (the tests' table limit): a forced compaction is asked for,
    // finds no room (the hook), and with the flush waiting that makes the core full.
    lsm::TABLE_LIMIT[c].store(1, Ordering::SeqCst);
    lsm::COMPACT_NOSPACE[c].store(true, Ordering::SeqCst);
    let runs = lsm::COMPACT_RUNS[c].load(Ordering::SeqCst);
    expect(&cmd(&[b"SET", &filler[1], b"waits"]), OK, "SET");
    lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    freeze(c);
    let full = wait_for(c, "a full core", |i| i.disk_full);
    assert_eq!(full.stats.disk_fulls, looked.stats.disk_fulls + 1, "{full:?}");
    settle(300);
    let i = lsm_info(c);
    let (s, b) = (&i.stats, &looked.stats);
    assert!(i.disk_full && i.frozen == 1 && !i.compacting, "{i:?}");
    assert!(i.new_deletes.0 == TIMER_MANY as u64, "the expired entries are a cleanup's worth: {i:?}");
    // The run that made it full, and one more by the look at the expiry; then nothing.
    assert_eq!(
        (lsm::COMPACT_RUNS[c].load(Ordering::SeqCst) - runs, s.expiry_wakes, s.compactions_refused, s.cleanups),
        (2, b.expiry_wakes + 1, b.compactions_refused + 2, b.cleanups),
        "{i:?}"
    );
    assert!(i.looked_at >= at, "{i:?}");
    assert_eq!((i.next_expiry, i.timer), (None, None), "{i:?}");
    // The hooks off: the flush goes ahead, the core is not full any more.
    lsm::COMPACT_NOSPACE[c].store(false, Ordering::SeqCst);
    lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
    run_on(c, kick_flusher_here, 0).expect("run_on");
    wait_for(c, "the waiting store's flush", |i| i.frozen == 0 && !i.flushing && !i.compacting);
    wait_quiet(&mut [], &mut Shared::new());
}
