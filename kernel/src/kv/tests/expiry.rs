//! Commands judge key expiry by their core's cached time (roadmap 8.2b-i, ADR 0013 "One clock per core"): a key
//! given an expiry a little ahead reads as present in the stretch that set it and as absent once the owner's cached
//! time has reached the expiry, exactly then. No command sets an expiry before roadmap 8.3, so the test writes the
//! key through the store, on its owner; the reads go through the commands (`execute` on the owner, then a
//! connection).

use alloc::{vec, vec::Vec};

use kvstore::{exec, logged::NoLog};

use super::{MemPipe, cmd, ends_with_n_replies, keys_of, serve, setup};
use crate::{
    cpu::cpu_count,
    kv::{Args, Op, Outcome, Ran, execute, hasher, lsm, wal, with_store},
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
