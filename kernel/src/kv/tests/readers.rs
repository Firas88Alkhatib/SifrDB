//! In-QEMU tests of a core's readers (roadmap 8.1d, `kv::lsm` "Fair reads"): long jobs on every general reader do not
//! hold up one-key table reads, neither kind keeps the other from starting, one job wakes one reader, a multi-key job
//! over cached blocks lets the network run, an engine stopped or broken with both rings filled, a short read that fails
//! next to long jobs, commands and flushes during a multi-key job's pauses, and random pushes of both kinds.

use alloc::{format, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    YieldNow, bulk, cmd,
    holds::{NIL, OK, Remote, ask, del, int, jobs_on, one_reply, set_all, until, wait_quiet},
    keys_of,
    lsm::{flush_all, freeze_at_all, lsm_info, wake_readers},
    mget::{Line, array, expect, head, mget, no_charge, passes, polls_during_jobs},
    mset::{break_engine_here, msetnx, set_no_cache_here},
    wal::{Client, Session, drive, get, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    kv::{
        gather::{PACE_HELD, PACE_HOLD},
        jobs,
        lsm::{
            self, GENERAL_PAUSE, GENERAL_PAUSED, PIECE_FAIL, READ_HOLD, READ_PAUSE, READER_LOOKS, READERS, ReadersInfo,
            SHORT_READERS, STRANDED, TAKEN_OVER,
        },
        server::Shared,
    },
    reactor::block_on,
    run_on,
    time::{self, Duration},
};

/// A session whose tables come only from [`flush_all`], with no block cache on core `c`: every table read of it goes
/// to the disk.
fn cold_session(c: usize) -> Session {
    let s = Session::start();
    freeze_at_all(8 << 20);
    run_on(c, set_no_cache_here, 0).expect("run_on");
    s
}

fn exists(keys: &[Vec<u8>]) -> Vec<u8> {
    let mut args: Vec<&[u8]> = alloc::vec![b"EXISTS"];
    args.extend(keys.iter().map(Vec::as_slice));
    cmd(&args)
}

/// Sends `input` on `l` and polls until core `c` has `jobs` jobs.
fn park(l: &mut Line, sh: &mut Shared, input: &[u8], c: usize, jobs: usize) {
    l.until(sh, input, "the jobs", |_| jobs_on(c).jobs == jobs);
}

/// Two values of core `c`'s counters `of`.
fn pair(of: &[[AtomicUsize; 2]], c: usize) -> [usize; 2] {
    of[c].each_ref().map(|n| n.load(Ordering::SeqCst))
}

/// More long jobs than general readers, all of them in their first device read: then a GET and an INCR of other cold
/// keys are answered while every long job still runs. MGETs, EXISTS, DELs, MSETNX (its keys all on one core, and the
/// check of one over two), and scans (DBSIZE, KEYS); on this core and a remote one.
/// Every general reader has a long job (none is kept back), and the short-only ones take none.
#[test_case]
fn readers_long_jobs_do_not_hold_up_one_key_reads() {
    for c in [get_cpu_id(), 1] {
        let _s = cold_session(c);
        let n = READERS + 2;
        for kind in ["mget", "exists", "del", "msetnx", "msetnx-check", "scan", "keys"] {
            let keys = keys_of(c, 3 * n, &format!("readers-long-{kind}"));
            let short = keys_of(c, 2, &format!("readers-short-{kind}"));
            let far = keys_of(2, 1, &format!("readers-far-{kind}"));
            set_all(&keys, b"long");
            set_all(&short, b"41");
            flush_all();
            let total: usize = (0..cpu_count()).map(|c| run_on(c, store_len_here, 0).expect("run_on") as usize).sum();
            assert_eq!(total, 0, "{kind}: a key is still in memory");
            let mut sh = Shared::new();
            let size = ask(&cmd(&[b"DBSIZE"]), 1);
            let ask_long = |chunk: &[Vec<u8>]| match kind {
                "mget" => (mget(chunk), array([Some(&b"long"[..]); 3])),
                "exists" => (exists(chunk), b":3\r\n".to_vec()),
                "del" => (del(chunk), b":3\r\n".to_vec()),
                "msetnx" => (msetnx(chunk, b"no"), int(0)),
                "msetnx-check" => (msetnx(&[chunk, &far].concat(), b"no"), int(0)),
                "keys" => (cmd(&[b"KEYS", &chunk[0]]), array([Some(&chunk[0][..])])),
                _ => (cmd(&[b"DBSIZE"]), size.clone()),
            };
            GENERAL_PAUSE[c].store(true, Ordering::SeqCst);
            let mut long: Vec<(Line, Vec<u8>)> = Vec::new();
            for chunk in keys.chunks(3) {
                let (input, want) = ask_long(chunk);
                let mut l = Line::new(usize::MAX);
                l.until(&mut sh, &input, "a pass", |_| true);
                long.push((l, want));
            }
            let deadline = time::now() + Duration::from_secs(20);
            while GENERAL_PAUSED[c].load(Ordering::SeqCst) < READERS {
                assert!(time::now() < deadline, "{kind}, core {c}: not every general reader has a long job");
                long.iter_mut().for_each(|(l, _)| passes(l, &mut sh, 1));
            }
            // The short ones on connections (and credits) of their own.
            expect(&cmd(&[b"GET", &short[0]]), &bulk(b"41"), kind);
            expect(&cmd(&[b"INCR", &short[1]]), b":42\r\n", kind);
            long.iter_mut().for_each(|(l, _)| passes(l, &mut sh, 5));
            assert_eq!(GENERAL_PAUSED[c].load(Ordering::SeqCst), READERS, "{kind}, core {c}: a long job went on");
            assert!(long.iter().all(|(l, _)| l.out.is_empty()), "{kind}, core {c}: a long job was answered");
            GENERAL_PAUSE[c].store(false, Ordering::SeqCst);
            for (l, want) in &mut long {
                l.answers(&mut sh, b"", want, kind);
            }
            if kind.starts_with("msetnx") {
                assert_eq!(get(&keys[0]), bulk(b"long"), "{kind}: a refused MSETNX set a key");
                assert_eq!(get(&far[0]), NIL, "{kind}: a refused MSETNX set a key");
            }
            no_charge(kind);
            wait_quiet(&mut [], &mut sh);
        }
    }
}

/// This core's records in memory (active and frozen stores).
fn store_len_here(_: usize) -> u64 {
    crate::kv::with_store(|m| m.active().entries() + m.frozen().len()).unwrap_or(0) as u64
}

/// One-key reads and multi-key ones wait for core `c`'s readers (held), more of each than there are readers; released,
/// general readers take long jobs while short ones wait, and short ones while long ones wait: neither kind has to
/// wait until the other's ring is empty. Every answer is right.
#[test_case]
fn readers_take_both_kinds_in_turns() {
    let c = 1;
    let _s = cold_session(c);
    let (gets, mgets) = (keys_of(c, 40, "readers-turn-s"), keys_of(c, 2 * 20, "readers-turn-l"));
    set_all(&gets, b"short");
    set_all(&mgets, b"long");
    flush_all();
    let before = pair(&TAKEN_OVER, c);
    READ_HOLD[c].store(true, Ordering::SeqCst);
    // A credit budget per connection.
    let mut lines: Vec<(Line, Shared, Vec<u8>)> = Vec::new();
    let mut queued = 0;
    for ch in gets.chunks(8) {
        let input: Vec<u8> = ch.iter().flat_map(|k| cmd(&[b"GET", k])).collect();
        let (mut l, mut sh) = (Line::new(usize::MAX), Shared::new());
        queued += ch.len();
        park(&mut l, &mut sh, &input, c, queued);
        lines.push((l, sh, bulk(b"short").repeat(ch.len())));
    }
    for ch in mgets.chunks(10) {
        let input: Vec<u8> = ch.chunks(2).flat_map(mget).collect();
        let (mut l, mut sh) = (Line::new(usize::MAX), Shared::new());
        queued += ch.len() / 2;
        park(&mut l, &mut sh, &input, c, queued);
        lines.push((l, sh, array([Some(&b"long"[..]); 2]).repeat(ch.len() / 2)));
    }
    assert!(lines.iter().all(|(l, ..)| l.out.is_empty()), "answered with the readers held");
    READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    for (l, sh, want) in &mut lines {
        l.answers(sh, b"", want, "in turns");
    }
    let [short, long] = pair(&TAKEN_OVER, c);
    let (short, long) = (short - before[0], long - before[1]);
    assert!(long > 0, "no long job started while a short one waited");
    assert!(short > 0, "no short job started while a long one waited");
    wait_quiet(&mut [], &mut Shared::new());
}

/// A lone job wakes one reader that serves it (a short one a short-only reader, a long one a general one), and no
/// other: the reader looks for a job twice, at its wake and after the job.
#[test_case]
fn readers_a_lone_job_wakes_one_reader() {
    let c = 1;
    let _s = cold_session(c);
    let k = keys_of(c, 3, "readers-lone");
    set_all(&k, b"v");
    flush_all();
    let two = array([Some(&b"v"[..]); 2]);
    for round in 0..20 {
        for (input, want, looks) in [
            (cmd(&[b"GET", &k[0]]), bulk(b"v"), [2, 0]),
            (mget(&k[1..]), two.clone(), [0, 2]),
            (cmd(&[b"STRLEN", &k[0]]), b":1\r\n".to_vec(), [2, 0]),
            (exists(&k[1..]), b":2\r\n".to_vec(), [0, 2]),
        ] {
            let before = pair(&READER_LOOKS, c);
            expect(&input, &want, "a lone job");
            // The second look comes right after the answer.
            let deadline = time::now() + Duration::from_secs(10);
            loop {
                let now = pair(&READER_LOOKS, c);
                let seen = [now[0] - before[0], now[1] - before[1]];
                assert!(seen[0] <= looks[0] && seen[1] <= looks[1], "round {round}: looks {seen:?}, want {looks:?}");
                if seen == looks {
                    break;
                }
                assert!(time::now() < deadline, "round {round}: looks {seen:?}, want {looks:?}");
                block_on(YieldNow(false));
            }
        }
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// EXISTS, MSETNX (511 of them: the most a request takes) and DEL of 1000 keys whose blocks are all cached: no read waits for the disk, and still the core polls its
/// devices every 64 keys (as MGET's test).
#[test_case]
fn readers_multi_key_jobs_from_the_cache_let_the_network_run() {
    let _s = Session::start();
    let c = 1;
    let keys = keys_of(c, 1000, "readers-cached");
    for chunk in keys.chunks(100) {
        set_all(chunk, &[b'c'; 100]);
    }
    flush_all();
    expect(&exists(&keys), b":1000\r\n", "cold");
    let read = lsm_info(c).stats.blocks_read;
    for (what, n, input, want) in [
        ("EXISTS", 1000, exists(&keys), int(1000)),
        ("MSETNX", 511, msetnx(&keys[..511], b"no"), int(0)),
        ("DEL", 1000, del(&keys), int(1000)),
    ] {
        let polls = polls_during_jobs(c, || expect(&input, &want, what));
        assert_eq!(lsm_info(c).stats.blocks_read, read, "{what}: a block was not cached: the test is vacuous");
        assert!(polls >= n / 64 - 2, "{what}: the devices were polled {polls} times during {n} cached reads");
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// The engine of core 1 stops with jobs in both rings (its readers held): every task ends. After its restart the new
/// engine's readers answer the jobs left behind.
#[test_case]
fn readers_stop_with_both_rings_filled() {
    fn read_again_here(_: usize) -> u64 {
        jobs::read_again_here();
        0
    }
    let c = 1;
    let _s = cold_session(c);
    let (gets, mgets) = (keys_of(c, 8, "readers-stop-s"), keys_of(c, 2 * 10, "readers-stop-l"));
    set_all(&gets, b"short");
    set_all(&mgets, b"long");
    flush_all();
    READ_HOLD[c].store(true, Ordering::SeqCst);
    let (mut s, mut ssh) = (Line::new(usize::MAX), Shared::new());
    let input: Vec<u8> = gets.iter().flat_map(|k| cmd(&[b"GET", k])).collect();
    park(&mut s, &mut ssh, &input, c, gets.len());
    let (mut l, mut lsh) = (Line::new(usize::MAX), Shared::new());
    let input: Vec<u8> = mgets.chunks(2).flat_map(mget).collect();
    park(&mut l, &mut lsh, &input, c, gets.len() + mgets.len() / 2);
    // Stops the engine (which checks that its tasks ended) and starts one from the disk, its readers held too.
    recover(c);
    assert_eq!(jobs_on(c).jobs, gets.len() + mgets.len() / 2, "a stopped reader took a job");
    assert!(s.out.is_empty() && l.out.is_empty());
    READ_HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, read_again_here, 0).expect("run_on");
    s.answers(&mut ssh, b"", &bulk(b"short").repeat(gets.len()), "the one-key reads");
    l.answers(&mut lsh, b"", &array([Some(&b"long"[..]); 2]).repeat(mgets.len() / 2), "the multi-key reads");
    assert_eq!(ask(&cmd(&[b"SET", &gets[0], b"after"]), 1), OK);
    wait_quiet(&mut [], &mut Shared::new());
}

/// Core `c`'s readers and rings.
fn readers(c: usize) -> ReadersInfo {
    fn here(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `Option<ReadersInfo>`, alive and not otherwise used until `run_on` returned.
        unsafe { *(arg as *mut Option<ReadersInfo>) = lsm::readers_here() };
        0
    }
    let mut out: Option<ReadersInfo> = None;
    run_on(c, here, &mut out as *mut Option<ReadersInfo> as usize).expect("run_on");
    out.expect("no engine")
}

/// Polls until core `c`'s readers are as `want`.
fn until_readers(c: usize, sh: &mut Shared, want: ReadersInfo, what: &str) {
    let deadline = time::now() + Duration::from_secs(10);
    loop {
        let now = readers(c);
        if now == want {
            return;
        }
        assert!(time::now() < deadline, "{what}, core {c}: {now:?}, want {want:?}");
        drive(&mut [], sh, 1);
    }
}

/// A cached value counts by its bytes too: 60 keys (fewer than a pause's 64) of 20 KiB each still pause, every 256 KiB.
#[test_case]
fn readers_large_cached_values_let_the_network_run() {
    let _s = Session::start();
    freeze_at_all(8 << 20);
    let c = 1;
    let keys = keys_of(c, 60, "readers-cached-big");
    let v = [b'c'; 20 << 10];
    for k in &keys {
        expect(&cmd(&[b"SET", k, &v]), OK, "SET");
    }
    flush_all();
    expect(&exists(&keys), &int(60), "cold");
    let read = lsm_info(c).stats.blocks_read;
    for (what, input) in [("EXISTS", exists(&keys)), ("DEL", del(&keys))] {
        let polls = polls_during_jobs(c, || expect(&input, &int(60), what));
        assert_eq!(lsm_info(c).stats.blocks_read, read, "{what}: a block was not cached: the test is vacuous");
        // 1200 KiB: 4 pauses; the watcher may miss the first.
        assert!(polls >= 3, "{what}: the devices were polled {polls} times during 1200 KiB of cached reads");
    }
    wait_quiet(&mut [], &mut Shared::new());
}

/// Short jobs beyond the short-only readers go to parked general ones, up to the last; then they queue. Long jobs beyond
/// the general readers queue while short-only ones are parked, which are not woken for them, and still serve a short one.
#[test_case]
fn readers_a_push_wakes_a_reader_that_serves_it() {
    let (g, s) = (READERS as u8, SHORT_READERS as u8);
    for c in [get_cpu_id(), 1] {
        let _s = cold_session(c);
        let shorts = keys_of(c, READERS + SHORT_READERS + 1, "readers-push-s");
        let longs = keys_of(c, 2 * (READERS + 1), "readers-push-l");
        set_all(&shorts, b"s");
        set_all(&longs, b"l");
        flush_all();
        let mut sh = Shared::new();
        until_readers(c, &mut sh, ReadersInfo { parked: [s, g], busy: [0, 0], queued: [0, 0] }, "idle");
        READ_PAUSE[c].store(true, Ordering::SeqCst);
        let mut lines = Vec::new();
        for (i, k) in shorts.iter().enumerate() {
            let mut l = Line::new(usize::MAX);
            l.until(&mut sh, &cmd(&[b"GET", k]), "a pass", |_| true);
            lines.push(l);
            let n = i as u8 + 1;
            let busy = [n.min(s), n.saturating_sub(s).min(g)];
            let want = ReadersInfo { parked: [s - busy[0], g - busy[1]], busy, queued: [n - busy[0] - busy[1], 0] };
            until_readers(c, &mut sh, want, &format!("{n} short jobs"));
        }
        READ_PAUSE[c].store(false, Ordering::SeqCst);
        lines.iter_mut().for_each(|l| l.answers(&mut sh, b"", &bulk(b"s"), "a short job"));
        until_readers(c, &mut sh, ReadersInfo { parked: [s, g], busy: [0, 0], queued: [0, 0] }, "idle again");

        GENERAL_PAUSE[c].store(true, Ordering::SeqCst);
        let looks = pair(&READER_LOOKS, c);
        let mut lines = Vec::new();
        for (i, k) in longs.chunks(2).enumerate() {
            let mut l = Line::new(usize::MAX);
            l.until(&mut sh, &mget(k), "a pass", |_| true);
            lines.push(l);
            let n = i as u8 + 1;
            let want = ReadersInfo { parked: [s, g - n.min(g)], busy: [0, n.min(g)], queued: [0, n - n.min(g)] };
            until_readers(c, &mut sh, want, &format!("{n} long jobs"));
        }
        assert_eq!(pair(&READER_LOOKS, c)[0], looks[0], "a short-only reader was woken for a long job");
        expect(&cmd(&[b"GET", &shorts[0]]), &bulk(b"s"), "a short job past a queued long one");
        GENERAL_PAUSE[c].store(false, Ordering::SeqCst);
        lines.iter_mut().for_each(|l| l.answers(&mut sh, b"", &array([Some(&b"l"[..]); 2]), "a long job"));
        wait_quiet(&mut [], &mut sh);
    }
}

/// A long job and then a short one pushed in one pass, every reader parked: both start, whichever the first reader to
/// look takes. The general reader woken for the long job finds both rings filled and takes the short one: the long one
/// must not stay in its ring while other general readers are parked.
#[test_case]
fn readers_a_long_and_a_short_job_pushed_together_both_start() {
    // This core: both commands of the pipeline run in one poll of the connection, before any reader looks.
    let c = get_cpu_id();
    let _s = cold_session(c);
    let k = keys_of(c, 3, "readers-together");
    set_all(&k, b"v");
    flush_all();
    let mut sh = Shared::new();
    let (g, s) = (READERS as u8, SHORT_READERS as u8);
    until_readers(c, &mut sh, ReadersInfo { parked: [s, g], busy: [0, 0], queued: [0, 0] }, "idle");
    let (l, g1) = (mget(&k[..2]), cmd(&[b"GET", &k[2]]));
    let (lw, gw) = (array([Some(&b"v"[..]); 2]), bulk(b"v"));
    for (what, input, want) in [
        ("short, long", [&g1[..], &l].concat(), [&gw[..], &lw].concat()),
        ("long, short", [&l[..], &g1].concat(), [&lw[..], &gw].concat()),
    ] {
        READ_PAUSE[c].store(true, Ordering::SeqCst);
        let mut line = Line::new(usize::MAX);
        line.until(&mut sh, &input, "both jobs", |_| jobs_on(c).jobs == 2);
        let deadline = time::now() + Duration::from_secs(5);
        loop {
            let r = readers(c);
            if r.busy[0] + r.busy[1] == 2 {
                break;
            }
            assert!(time::now() < deadline, "{what}: a job waits in its ring next to parked readers: {r:?}");
            passes(&mut line, &mut sh, 1);
        }
        READ_PAUSE[c].store(false, Ordering::SeqCst);
        line.answers(&mut sh, b"", &want, what);
        wait_quiet(&mut [], &mut sh);
    }
}

/// Random short and long jobs (one-key and multi-key reads, scans) from pipelining connections of this core and clients
/// on every core, with random gaps so that readers park and wake all the time: every one is answered, right, and after
/// no look of a reader was a job left in a ring next to a parked reader that serves it, none woken for it.
#[test_case]
fn readers_random_pushes_are_answered_and_strand_no_job() {
    for c in [1, get_cpu_id()] {
        let _s = cold_session(c);
        let keys = keys_of(c, 200, "readers-random");
        set_all(&keys, b"value");
        flush_all();
        let mut seed = 0x81d_u64 + c as u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let mut made = [0u64; 2];
        let mut command = |below: &mut dyn FnMut(usize) -> usize| {
            let kind = below(16);
            made[usize::from(kind >= 9)] += 1;
            let at = below(keys.len() - 5);
            let n = 2 + below(4);
            let some = &keys[at..at + n];
            match kind {
                0..=4 => (cmd(&[b"GET", &some[0]]), bulk(b"value")),
                5..=6 => (cmd(&[b"STRLEN", &some[0]]), int(5)),
                7..=8 => (cmd(&[b"EXISTS", &some[0]]), int(1)),
                9..=12 => (mget(some), array(some.iter().map(|_| Some(&b"value"[..])))),
                13..=14 => (exists(some), int(n)),
                _ => (cmd(&[b"DBSIZE"]), int(keys.len())),
            }
        };
        let (stranded, looks) = (STRANDED[c].load(Ordering::SeqCst), pair(&READER_LOOKS, c));
        // One command at a time, from every other core and from core `c` itself.
        let remotes: Vec<_> = (0..cpu_count())
            .filter(|&r| r != get_cpu_id())
            .map(|r| {
                // MGET's reply is an array: these clients know one-line and bulk replies only.
                let of: Vec<_> =
                    core::iter::repeat_with(|| command(&mut below)).filter(|(_, w)| w[0] != b'*').take(300).collect();
                let (cmds, wants): (Vec<_>, Vec<_>) = of.into_iter().unzip();
                (Remote::start(r, cmds), wants)
            })
            .collect();
        let mut lines: Vec<(Line, Shared, Vec<u8>)> =
            (0..6).map(|_| (Line::new(usize::MAX), Shared::new(), Vec::new())).collect();
        for _ in 0..1500 {
            let (l, sh, want) = &mut lines[below(6)];
            let mut input = Vec::new();
            for _ in 0..1 + below(3) {
                let (i, w) = command(&mut below);
                input.extend(i);
                want.extend(w);
            }
            l.until(sh, &input, "a pass", |_| true);
            if below(4) == 0 {
                let n = below(12);
                passes(l, sh, n);
            }
        }
        for (i, (l, sh, want)) in lines.iter_mut().enumerate() {
            l.answers(sh, b"", want, &format!("connection {i}"));
        }
        until(&mut [], &mut Shared::new(), "the remote clients", |_| remotes.iter().all(|(r, _)| r.done()));
        for (i, (r, wants)) in remotes.iter().enumerate() {
            assert_eq!(r.replies().len(), wants.len());
            for (n, (got, want)) in r.replies().iter().zip(wants).enumerate() {
                assert!(got == want, "client {i}, command {n}: {:?}, want {:?}", head(got), head(want));
            }
        }
        wait_quiet(&mut [], &mut Shared::new());
        let after = pair(&READER_LOOKS, c);
        let idle = ReadersInfo { parked: [SHORT_READERS as u8, READERS as u8], busy: [0, 0], queued: [0, 0] };
        until_readers(c, &mut Shared::new(), idle, "at the end");
        let stranded = STRANDED[c].load(Ordering::SeqCst) - stranded;
        info!(
            "readers: core {c}: {made:?} jobs, {:?} looks, {stranded} strandings",
            [0, 1].map(|i| after[i] - looks[i])
        );
        assert!(made[0] > 500 && made[1] > 500 && (0..2).all(|i| after[i] - looks[i] > 200), "vacuous");
        assert_eq!(stranded, 0, "core {c}: a job stayed in a ring next to a parked reader that serves it");
    }
}

/// With long jobs on every general reader, short reads fail (more of them than there are short-only readers): each answers
/// its error and changes nothing, the next ones on the same reader and key are right, and the long jobs do not notice.
#[test_case]
fn readers_a_short_read_that_fails_fails_alone() {
    for c in [get_cpu_id(), 1] {
        let _s = cold_session(c);
        let keys = keys_of(c, 3 * READERS, "readers-fail-l");
        let short = keys_of(c, 1, "readers-fail-s").remove(0);
        // Read in several commands: only such a read meets `PIECE_FAIL`, and the long jobs' are of one.
        let big = keys_of(c, 1, "readers-fail-big").remove(0);
        let v: Vec<u8> = (0..600usize << 10).map(|i| (i as u8).wrapping_mul(31) ^ (i >> 8) as u8).collect();
        set_all(&keys, b"long");
        set_all(core::slice::from_ref(&short), b"41");
        expect(&cmd(&[b"SET", &big, &v]), OK, "SET");
        flush_all();
        GENERAL_PAUSE[c].store(true, Ordering::SeqCst);
        let mut sh = Shared::new();
        let mut long = Vec::new();
        for (i, chunk) in keys.chunks(3).enumerate() {
            let (input, want) = match i % 3 {
                0 => (mget(chunk), array([Some(&b"long"[..]); 3])),
                1 => (exists(chunk), int(3)),
                _ => (del(chunk), int(3)),
            };
            let mut l = Line::new(usize::MAX);
            l.until(&mut sh, &input, "a pass", |_| true);
            long.push((l, want));
        }
        let all = ReadersInfo { parked: [SHORT_READERS as u8, 0], busy: [0, READERS as u8], queued: [0, 0] };
        until_readers(c, &mut sh, all, "a long job on every general reader");
        for i in 0..2 * SHORT_READERS + 1 {
            PIECE_FAIL[c].store(true, Ordering::SeqCst);
            let input = if i % 2 == 0 { cmd(&[b"GET", &big]) } else { cmd(&[b"APPEND", &big, b"+"]) };
            expect(&input, b"-ERR table read failed\r\n", "a failing read");
            assert!(!PIECE_FAIL[c].load(Ordering::SeqCst), "the read did not fail");
        }
        expect(&cmd(&[b"STRLEN", &big]), &int(v.len()), "after the failures");
        expect(&cmd(&[b"GET", &big]), &bulk(&v), "after the failures");
        expect(&cmd(&[b"INCR", &short]), &int(42), "after the failures");
        until_readers(c, &mut sh, all, "after the failures");
        assert!(long.iter().all(|(l, _)| l.out.is_empty()), "a long job was answered");
        GENERAL_PAUSE[c].store(false, Ordering::SeqCst);
        for (l, want) in &mut long {
            l.answers(&mut sh, b"", want, "a long job");
        }
        no_charge("after the failures");
        wait_quiet(&mut [], &mut sh);
    }
}

/// The engine of core 1 breaks (no more flushes) with jobs of every kind in both rings: the reads and a write that fits
/// in memory answer as ever, and MSETNX's check refuses (its writes might not). Then a restart, and all of it is there.
#[test_case]
fn readers_an_engine_breaks_with_both_rings_filled() {
    let c = 1;
    let _s = cold_session(c);
    let (gets, longs) = (keys_of(c, 6, "readers-broke-s"), keys_of(c, 8, "readers-broke-l"));
    let (gone, fresh) = (keys_of(c, 2, "readers-broke-d"), keys_of(c, 2, "readers-broke-nx"));
    let far = keys_of(2, 1, "readers-broke-far");
    set_all(&gets, b"7");
    set_all(&longs, b"long");
    set_all(&[&gone[..], &fresh].concat(), b"d");
    flush_all();
    // A deletion in the tables: MSETNX's check must read them.
    expect(&del(&fresh), &int(2), "DEL");
    flush_all();
    let size = gets.len() + longs.len() + gone.len();
    READ_HOLD[c].store(true, Ordering::SeqCst);
    let mut lines: Vec<(Line, Shared, Vec<u8>)> = Vec::new();
    let mut jobs = 0;
    for (input, want) in [
        // First: a scan begins once no key is held.
        (cmd(&[b"DBSIZE"]), int(size)),
        (cmd(&[b"GET", &gets[0]]), bulk(b"7")),
        (cmd(&[b"INCR", &gets[1]]), int(8)),
        (cmd(&[b"APPEND", &gets[2], b"+"]), int(2)),
        (cmd(&[b"STRLEN", &gets[3]]), int(1)),
        (mget(&longs[..4]), array([Some(&b"long"[..]); 4])),
        (exists(&longs[4..]), int(4)),
        (del(&gone), int(2)),
        (msetnx(&[&fresh[..], &far].concat(), b"nx"), b"-ERR table read failed\r\n".to_vec()),
    ] {
        let (mut l, mut sh) = (Line::new(usize::MAX), Shared::new());
        let r = readers(c).queued;
        jobs += 1;
        l.until(&mut sh, &input, "the job", |_| readers(c).queued != r);
        lines.push((l, sh, want));
    }
    let r = readers(c);
    assert_eq!(usize::from(r.queued[0] + r.queued[1]), jobs, "{r:?}");
    assert_eq!(r.queued, [4, 5], "a job in the wrong ring");
    assert_eq!(run_on(c, break_engine_here, 0), Ok(1));
    assert!(lsm_info(c).broken && lines.iter().all(|(l, ..)| l.out.is_empty()));
    READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    for (i, (l, sh, want)) in lines.iter_mut().enumerate() {
        l.answers(sh, b"", want, &format!("job {i}, the engine broken"));
    }
    wait_quiet(&mut [], &mut Shared::new());
    recover(c);
    assert!(!lsm_info(c).broken);
    let want = [&b"7"[..], b"8", b"7+", b"7"];
    expect(&mget(&gets[..4]), &array(want.map(Some)), "after a restart");
    expect(&exists(&[&gone[..], &fresh, &far].concat()), &int(0), "after a restart");
    wait_quiet(&mut [], &mut Shared::new());
}

/// A multi-key job in a pause between its keys, which it holds; meanwhile commands on them and a freeze and a flush.
struct Paused {
    c: usize,
    keys: Vec<Vec<u8>>,
    /// The job's request and answer.
    input: Vec<u8>,
    want: Vec<u8>,
    /// What each key holds after the job.
    after: Option<&'static [u8]>,
}

const PAUSING: [&str; 4] = ["exists", "del", "msetnx", "msetnx-check"];

impl Paused {
    /// 100 keys of core `c` (a pause comes after 63). Most live in the tables alone; the first ones (looked at before the
    /// pause) and some behind it are in the active store too, so their state moves to a table during the pause.
    fn new(c: usize, kind: &str) -> Paused {
        let keys = keys_of(c, 100, &format!("readers-pause-{kind}"));
        let far = keys_of(2, 1, &format!("readers-pause-far-{kind}"));
        set_all(&keys, b"old");
        flush_all();
        let nx = kind.starts_with("msetnx");
        if nx {
            // Deleted: in the tables, then (below) in the active store.
            expect(&del(&keys), &int(100), "DEL");
            flush_all();
        }
        for part in [&keys[..10], &keys[80..90]] {
            set_all(part, b"v");
            if nx {
                expect(&del(part), &int(10), "DEL");
            }
        }
        let (input, want, after) = match kind {
            "exists" => (exists(&keys), int(100), None),
            "del" => (del(&keys), int(100), None),
            "msetnx" => (msetnx(&keys, b"nx"), int(1), Some(&b"nx"[..])),
            _ => (msetnx(&[&keys[..], &far].concat(), b"nx"), int(1), Some(&b"nx"[..])),
        };
        Paused { c, keys, input, want, after }
    }

    /// Sends the job, and `behind` right after it on the same connection; returns once the job is in its pause.
    fn start(&self, sh: &mut Shared, behind: &[u8]) -> Line {
        PACE_HOLD[self.c].store(true, Ordering::SeqCst);
        let mut l = Line::new(usize::MAX);
        let input = [&self.input[..], behind].concat();
        l.until(sh, &input, "the pause", |_| PACE_HELD[self.c].load(Ordering::SeqCst) == 1);
        l
    }

    /// A freeze and a flush of the store that had some of the keys, during the pause.
    fn flush(&self) {
        let before = lsm_info(self.c).stats.flushes;
        flush_all();
        assert!(lsm_info(self.c).stats.flushes > before, "nothing was flushed");
        assert_eq!(run_on(self.c, store_len_here, 0), Ok(0), "a key is still in memory");
        assert_eq!(PACE_HELD[self.c].load(Ordering::SeqCst), 1, "the job left its pause");
    }

    fn go_on(&self) {
        PACE_HOLD[self.c].store(false, Ordering::SeqCst);
    }
}

/// Writes to a paused job's keys, from its own connection, another one and a client on another core, wait until it is
/// done, whether the job looked at the key before its pause or will after it, and a flush meanwhile moves some of the
/// keys: the job answers as of before the writes, then they run.
#[test_case]
fn readers_writes_wait_for_a_paused_job() {
    for c in [get_cpu_id(), 1] {
        for kind in PAUSING {
            let what = &format!("{kind}, core {c}");
            let _s = cold_session(c);
            let p = Paused::new(c, kind);
            let k = &p.keys;
            let mut sh = Shared::new();
            let behind = [cmd(&[b"SET", &k[0], b"new"]), cmd(&[b"APPEND", &k[70], b"+"]), del(&k[99..])].concat();
            let mut l = p.start(&mut sh, &behind);
            let mut cl: Vec<_> = [cmd(&[b"SET", &k[1], b"other"]), cmd(&[b"APPEND", &k[85], b"+"]), del(&k[98..99])]
                .into_iter()
                .map(Client::small)
                .collect();
            let r = Remote::start(3, alloc::vec![cmd(&[b"APPEND", &k[2], b"+"])]);
            // The job, three writes of this core's connections, the other core's.
            until(&mut cl, &mut sh, "the writes waiting", |_| jobs_on(c).registered >= 5);
            p.flush();
            drive(&mut cl, &mut sh, 100);
            passes(&mut l, &mut sh, 20);
            assert!(
                l.out.is_empty() && !r.done() && cl.iter().all(|c| c.out.is_empty()),
                "{what}: a write did not wait"
            );
            p.go_on();
            // What the job leaves: EXISTS the old values, "v" where the active store had a newer one.
            let old = |i: usize| match (kind, p.after) {
                ("exists", _) if i < 10 || (80..90).contains(&i) => &b"v"[..],
                ("exists", _) => b"old",
                (_, v) => v.unwrap_or(b""),
            };
            let there = usize::from(kind != "del");
            let want = [&p.want[..], OK, &int(old(70).len() + 1), &int(there)].concat();
            l.answers(&mut sh, b"", &want, what);
            until(&mut cl, &mut sh, "the writes", |cl| r.done() && cl.iter().all(|c| one_reply(&c.out)));
            assert_eq!(cl[0].out, OK, "{what}");
            assert_eq!(cl[1].out, int(old(85).len() + 1), "{what}");
            assert_eq!(cl[2].out, int(there), "{what}");
            assert_eq!(r.replies()[0], int(old(2).len() + 1), "{what}");
            let plus = |i: usize| [old(i), b"+"].concat();
            let values =
                [Some(b"new".to_vec()), Some(b"other".to_vec()), Some(plus(2)), Some(plus(70)), Some(plus(85))];
            let mut want: Vec<Option<Vec<u8>>> = values.into();
            want.extend([98, 99].map(|_| None));
            // Two the writes left alone, on both sides of the pause.
            want.extend([3, 90].map(|i| (kind != "del").then(|| old(i).to_vec())));
            let ask: Vec<_> = [0, 1, 2, 70, 85, 98, 99, 3, 90].map(|i: usize| k[i].clone()).into();
            expect(&mget(&ask), &array(want.iter().map(Option::as_deref)), what);
            wait_quiet(&mut cl, &mut sh);
        }
    }
}

/// A FLUSHALL sent during a job's pause (after a flush moved some of its keys) waits for it: the job answers as of
/// before, then nothing is left; a write behind the FLUSHALL stays.
#[test_case]
fn readers_flushall_waits_for_a_paused_job() {
    for c in [get_cpu_id(), 1] {
        for kind in PAUSING {
            let what = &format!("{kind}, core {c}");
            let _s = cold_session(c);
            let p = Paused::new(c, kind);
            let mut sh = Shared::new();
            let mut l = p.start(&mut sh, b"");
            p.flush();
            let last = cmd(&[b"SET", &p.keys[5], b"last"]);
            let mut cl = alloc::vec![Client::small([cmd(&[b"FLUSHALL"]), last].concat())];
            until(&mut cl, &mut sh, "the FLUSHALL waiting", |_| jobs_on(c).registered >= 2);
            drive(&mut cl, &mut sh, 100);
            passes(&mut l, &mut sh, 20);
            assert!(l.out.is_empty() && cl[0].out.is_empty(), "{what}: FLUSHALL did not wait");
            p.go_on();
            // Together: a walk (MSETNX over two cores) needs its connection polled to let go of its keys.
            let deadline = time::now() + Duration::from_secs(20);
            while l.out.len() < p.want.len() || cl[0].out.len() < 2 * OK.len() {
                assert!(time::now() < deadline, "{what}: {:?}, {:?}", head(&l.out), head(&cl[0].out));
                drive(&mut cl, &mut sh, 1);
                passes(&mut l, &mut sh, 1);
            }
            assert_eq!(l.out, p.want, "{what}");
            assert_eq!(cl[0].out, OK.repeat(2), "{what}");
            expect(&cmd(&[b"DBSIZE"]), &int(1), what);
            expect(&exists(&p.keys), &int(1), what);
            assert_eq!(get(&p.keys[5]), bulk(b"last"), "{what}");
            wait_quiet(&mut cl, &mut sh);
        }
    }
}
