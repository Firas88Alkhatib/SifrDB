//! In-QEMU tests of durability (`kv::wal`, roadmap 6.2). The test binary runs the service with the WAL off (the boot
//! probe stops storage and the NVMe tests start, stop and write it); each test here opens a [`Session`]: storage
//! started, every core's range formatted with the running key hash's seed and its committer started, durability on.
//! Restarts are `wal::restart_here` on every core: the committer stopped, the store emptied, the log recovered from the
//! disk into it (what a reboot does after `kv::init`'s format-or-recover decision, which `boot_*` tests separately).
//! The disk is QEMU's `snapshot=on` test image: each session formats it again.

use alloc::{vec, vec::Vec};
use core::sync::atomic::Ordering;

use ::wal::superblock::{self, Found, Superblock};

use super::{MemPipe, YieldNow, bulk, cmd, ends_with_n_replies, keys_of, serve, setup};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    dma::{self, DmaBuf, SizeClass},
    drivers::{
        block::BlockDevice,
        nvme::{self, group, io::disk, storage},
    },
    kv::{
        gather, lsm, seed,
        server::{Conn, Shared},
        wal::{self, FAIL_NEXT, FULL, HOLD, Plan, Prepared, WalInfo},
    },
    reactor::block_on,
    run_on,
};

/// Storage running, every core's log formatted and started, durability on; [`Drop`] turns it all off again.
pub(super) struct Session;

impl Session {
    pub(super) fn start() -> Session {
        Session::start_with_range(0)
    }

    /// A session whose cores' ranges are at most `bytes` each (`wal::RANGE_LIMIT`; 0: the whole share): a small
    /// table area.
    pub(super) fn start_with_range(bytes: u64) -> Session {
        setup();
        storage::start(nvme::init().expect("nvme init")).expect("storage start");
        if bytes > 0 {
            let bs = u64::from(disk().expect("this core's disk").block_size());
            for c in 0..cpu_count() {
                wal::RANGE_LIMIT[c].store(bytes / bs, Ordering::SeqCst);
            }
        }
        for c in 0..cpu_count() {
            let r = run_on(c, format_here, seed() as usize).expect("run_on");
            assert_eq!(r, 1, "CPU {c}: formatting its log failed (see the serial log)");
        }
        wal::set_on(true);
        Session
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for c in 0..cpu_count() {
            HOLD[c].store(false, Ordering::SeqCst);
            FAIL_NEXT[c].store(false, Ordering::SeqCst);
            FULL[c].store(false, Ordering::SeqCst);
            lsm::FLUSH_HOLD[c].store(false, Ordering::SeqCst);
            lsm::DROP_HOLD[c].store(false, Ordering::SeqCst);
            lsm::TABLE_LIMIT[c].store(0, Ordering::SeqCst);
            lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
            lsm::COMMIT_HOLD[c].store(false, Ordering::SeqCst);
            lsm::COMPACT_HOLD[c].store(false, Ordering::SeqCst);
            lsm::COMPACT_PAUSE[c].store(false, Ordering::SeqCst);
            lsm::COMPACT_FAIL[c].store(false, Ordering::SeqCst);
            lsm::COMPACT_NOSPACE[c].store(false, Ordering::SeqCst);
            lsm::COMPACT_NOROOM[c].store(false, Ordering::SeqCst);
            lsm::STALL_FORCE[c].store(false, Ordering::SeqCst);
            lsm::COMPACT_FAULT[c].store(lsm::FAULT_NONE, Ordering::SeqCst);
            lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
            lsm::GENERAL_PAUSE[c].store(false, Ordering::SeqCst);
            gather::PACE_HOLD[c].store(false, Ordering::SeqCst);
            lsm::FLOOR_PAGES[c].store(0, Ordering::SeqCst);
            lsm::PIECE_FAIL[c].store(false, Ordering::SeqCst);
            dma::CARVE_LIMIT[c].store(0, Ordering::SeqCst);
            wal::FREE_LIMIT[c].store(0, Ordering::SeqCst);
        }
        group::HOLD_UNTIL.store(0, Ordering::SeqCst);
        group::PERMITS.store(0, Ordering::SeqCst);
        group::FAIL_NEXT.store(false, Ordering::SeqCst);
        group::SCAN_ONCE.store(0, Ordering::SeqCst);
        wal::set_on(false);
        for c in 0..cpu_count() {
            run_on(c, stop_here, 0).expect("run_on");
        }
        storage::stop().expect("storage stop");
        for c in 0..cpu_count() {
            wal::RANGE_LIMIT[c].store(0, Ordering::SeqCst);
        }
    }
}

fn format_here(seed: usize) -> u64 {
    match wal::restart_here(Some(seed as u64)) {
        Ok(_) => 1,
        Err(e) => {
            error!("wal test: CPU {}: format: {e:?}", get_cpu_id());
            0
        }
    }
}

/// Recovers this core's log into its emptied store: the records replayed, `u64::MAX` on an error.
fn recover_here(_: usize) -> u64 {
    match wal::restart_here(None) {
        Ok(r) => r.wal.records,
        Err(e) => {
            error!("wal test: CPU {}: recovery: {e:?}", get_cpu_id());
            u64::MAX
        }
    }
}

pub(super) fn stop_here(_: usize) -> u64 {
    wal::stop_here();
    0
}

pub(super) fn kick_here(_: usize) -> u64 {
    wal::kick_here();
    0
}

/// "Reboots" core `c`'s log: the records it replayed.
pub(super) fn recover(c: usize) -> u64 {
    let n = run_on(c, recover_here, 0).expect("run_on");
    assert_ne!(n, u64::MAX, "CPU {c}: recovery failed (see the serial log)");
    n
}

fn info_here(arg: usize) -> u64 {
    // SAFETY: `arg` is the caller's `Option<WalInfo>`, which it reads only after `run_on` returned.
    let out = unsafe { &mut *(arg as *mut Option<WalInfo>) };
    *out = wal::inspect(|i| *i);
    1
}

/// Core `c`'s log state.
pub(super) fn info(c: usize) -> WalInfo {
    let mut out: Option<WalInfo> = None;
    run_on(c, info_here, &mut out as *mut Option<WalInfo> as usize).expect("run_on");
    out.unwrap_or_else(|| panic!("CPU {c} has no log"))
}

/// `passes` reactor passes of the connection (input fed as it fits); the reply bytes it wrote.
pub(super) fn pump(conn: &mut Conn, sh: &mut Shared, pipe: &mut MemPipe, input: &[u8], passes: usize) -> Vec<u8> {
    block_on(async {
        let mut fed = 0;
        let mut out = Vec::new();
        for _ in 0..passes {
            fed += pipe.feed(&input[fed..]);
            conn.poll(pipe, sh);
            sh.flush_releases();
            out.append(&mut pipe.tx);
            YieldNow(false).await;
        }
        assert_eq!(fed, input.len(), "the input did not fit");
        out
    })
}

/// Sends `input` on a fresh connection and waits for `n` reply lines.
fn ask(input: &[u8], n: usize) -> Vec<u8> {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(1 << 16, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, input, ends_with_n_replies(n))
}

pub(super) fn get(key: &[u8]) -> Vec<u8> {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"GET", key]), complete_reply)
}

/// One complete simple, error, integer or bulk reply.
fn complete_reply(o: &[u8]) -> bool {
    let Some(eol) = o.windows(2).position(|w| w == b"\r\n") else { return false };
    if o[0] != b'$' || o.starts_with(b"$-1") {
        return true;
    }
    let n: usize = core::str::from_utf8(&o[1..eol]).ok().and_then(|s| s.parse().ok()).expect("bulk length");
    o.len() >= eol + 2 + n + 2
}

/// Every write command on keys of every core, then every core's log recovered: exactly the acknowledged state comes
/// back (SET, SET NX, GETSET, INCR, DECRBY, APPEND, a multi-key DEL across cores, FLUSHALL, a 1 MiB value).
#[test_case]
fn wal_every_write_survives_a_restart_on_every_core() {
    let _s = Session::start();
    let cores = cpu_count();
    let big: Vec<u8> = (0..1u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
    // Before FLUSHALL: gone after it.
    let gone: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "wal-gone").remove(0)).collect();
    let mut input = Vec::new();
    for k in &gone {
        input.extend(cmd(&[b"SET", k, b"old"]));
    }
    input.extend(cmd(&[b"FLUSHALL"]));
    assert_eq!(ask(&input, cores + 1), [b"+OK\r\n".repeat(cores), b"+OK\r\n".to_vec()].concat());
    // The writes, per core.
    let mut want_after = Vec::new();
    let dels: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "wal-del").remove(0)).collect();
    for (c, del) in dels.iter().enumerate() {
        let k = keys_of(c, 6, "wal-every");
        let mut input = Vec::new();
        let mut want = Vec::new();
        input.extend(cmd(&[b"SET", &k[0], b"v0"]));
        want.extend_from_slice(b"+OK\r\n");
        input.extend(cmd(&[b"SET", &k[0], b"no", b"NX"]));
        want.extend_from_slice(b"$-1\r\n");
        input.extend(cmd(&[b"SET", &k[1], b"yes", b"NX"]));
        want.extend_from_slice(b"+OK\r\n");
        input.extend(cmd(&[b"GETSET", &k[0], b"v1"]));
        want.extend(bulk(b"v0"));
        for _ in 0..3 {
            input.extend(cmd(&[b"INCR", &k[2]]));
        }
        want.extend_from_slice(b":1\r\n:2\r\n:3\r\n");
        input.extend(cmd(&[b"DECRBY", &k[2], b"10"]));
        want.extend_from_slice(b":-7\r\n");
        input.extend(cmd(&[b"APPEND", &k[3], b"ab"]));
        input.extend(cmd(&[b"APPEND", &k[3], b"cd"]));
        want.extend_from_slice(b":2\r\n:4\r\n");
        input.extend(cmd(&[b"SET", del, b"x"]));
        want.extend_from_slice(b"+OK\r\n");
        assert_eq!(ask(&input, 12), want, "core {c}");
        let (mut conn, mut sh) = setup();
        let mut pipe = MemPipe::new(4096, usize::MAX);
        assert_eq!(serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", &k[4], &big]), |o| o.len() >= 5), b"+OK\r\n");
        want_after.push((k[0].clone(), bulk(b"v1")));
        want_after.push((k[1].clone(), bulk(b"yes")));
        want_after.push((k[2].clone(), bulk(b"-7")));
        want_after.push((k[3].clone(), bulk(b"abcd")));
        want_after.push((k[4].clone(), bulk(&big)));
        want_after.push((k[5].clone(), b"$-1\r\n".to_vec()));
    }
    // One DEL over keys of every core, and a missing one.
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    del.extend(dels.iter().map(|k| k.as_slice()));
    del.push(b"wal-missing");
    assert_eq!(ask(&cmd(&del), 1), alloc::format!(":{cores}\r\n").into_bytes());
    for k in gone.iter().chain(&dels) {
        want_after.push((k.clone(), b"$-1\r\n".to_vec()));
    }
    let mut records = 0;
    for c in 0..cores {
        let i = info(c);
        assert!(i.durable >= i.appended && i.appended > 0, "core {c}: {i:?}");
        assert_eq!((i.held, i.stalled, i.in_flight), (0, 0, false), "core {c}");
        assert_eq!(i.next.next_lsn, i.durable + 1, "core {c}: {i:?}");
        assert_eq!(i.sb.seed, seed(), "core {c}");
        // The 1 MiB value's batch gave its pages back.
        assert!(i.backed[0] <= wal::KEEP_PAGES && i.backed[1] == 0, "core {c}: {i:?}");
        records += recover(c);
    }
    // FLUSHALL's record per core, and at least the writes above.
    assert!(records >= (cores * 14) as u64, "{records} records replayed");
    for (k, want) in &want_after {
        let got = get(k);
        assert!(
            &got == want,
            "{}: {} bytes, want {}",
            alloc::string::String::from_utf8_lossy(k),
            got.len(),
            want.len()
        );
    }
    // Recovered twice: the log continues where the first recovery ended.
    let k = &want_after[0].0;
    assert_eq!(ask(&cmd(&[b"APPEND", k, b"!"]), 1), b":3\r\n");
    recover(0);
    assert_eq!(get(k), bulk(b"v1!"));
}

/// A write's reply (local and remote) waits until its record is durable; a read after it on another connection waits
/// too (it saw the write); a read on a core with nothing pending is answered at once even while the committer is held.
#[test_case]
fn wal_a_reply_waits_until_its_write_is_durable() {
    let _s = Session::start();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 2, "wal-wait");
        assert_eq!(ask(&cmd(&[b"SET", &k[1], b"other"]), 1), b"+OK\r\n");
        HOLD[c].store(true, Ordering::SeqCst);
        // Nothing pending: answered at once.
        assert_eq!(ask(&cmd(&[b"GET", &k[1]]), 2), bulk(b"other"));
        let (mut w, mut wsh) = setup();
        let mut wpipe = MemPipe::new(4096, usize::MAX);
        let out = pump(&mut w, &mut wsh, &mut wpipe, &cmd(&[b"SET", &k[0], b"v"]), 200);
        assert!(out.is_empty(), "core {c}: a write answered before it was durable: {out:?}");
        let i = info(c);
        assert_eq!(i.pending_records, 1, "core {c}: {i:?}");
        assert!(i.appended > i.durable, "core {c}: {i:?}");
        assert_eq!(i.held, usize::from(c != me), "core {c}: a remote reply is held on its owner");
        // A read that sees the pending write waits too.
        let (mut r, mut rsh) = setup();
        let mut rpipe = MemPipe::new(4096, usize::MAX);
        let mut out = pump(&mut r, &mut rsh, &mut rpipe, &cmd(&[b"GET", &k[0]]), 200);
        // A remote write and the remote read after it both wait on the owner (`Reply::Later`), released together.
        // The forwarded read reaches the owner after its reactor wakes (a doorbell, then a pass): 200 passes here can
        // be over before that, so keep pumping (the read must stay unanswered) until it is held, for up to 1 s.
        let want_held = if c != me { 2 } else { 0 };
        let deadline = crate::time::now() + crate::time::Duration::from_secs(1);
        while info(c).held != want_held && crate::time::now() < deadline {
            out.extend(pump(&mut r, &mut rsh, &mut rpipe, b"", 10));
        }
        assert!(out.is_empty(), "core {c}: a read of a non-durable write was answered: {out:?}");
        assert_eq!(info(c).held, want_held, "core {c}");
        HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_here, 0).expect("run_on");
        assert_eq!(serve(&mut w, &mut wsh, &mut wpipe, b"", |o| o.len() >= 5), b"+OK\r\n");
        assert_eq!(serve(&mut r, &mut rsh, &mut rpipe, b"", |o| o.len() >= 7), bulk(b"v"));
        let i = info(c);
        assert_eq!((i.durable, i.held, i.pending_records), (i.appended, 0, 0), "core {c}: {i:?}");
        assert!(i.stats.batches > 0 && i.stats.records >= 2, "core {c}: {i:?}");
        if c != me {
            assert!(i.stats.held >= 2, "core {c}: {i:?}");
        }
    }
}

fn report_here(_: usize) -> u64 {
    wal::print_report();
    0
}

/// The diagnosis counters (roadmap 7.5a): a write held past its batch counts one reply wait on the core that held it
/// (local: the connection's core; remote: the owner, not the connection's core), with its time; the batch's write and
/// flush times are recorded; the report resets only the largest times.
#[test_case]
fn wal_counts_reply_waits_and_batch_times() {
    let _s = Session::start();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 1, "wal-diag");
        let (before, before_me) = (info(c).stats, info(me).stats);
        HOLD[c].store(true, Ordering::SeqCst);
        let (mut w, mut wsh) = setup();
        let mut wpipe = MemPipe::new(4096, usize::MAX);
        let out = pump(&mut w, &mut wsh, &mut wpipe, &cmd(&[b"SET", &k[0], b"v"]), 200);
        assert!(out.is_empty(), "core {c}: answered while held: {out:?}");
        // Held for at least this long: the wait counted must cover it.
        let held = crate::time::Duration::from_millis(5);
        let until = crate::time::now() + held;
        while crate::time::now() < until {
            core::hint::spin_loop();
        }
        HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_here, 0).expect("run_on");
        assert_eq!(serve(&mut w, &mut wsh, &mut wpipe, b"", |o| o.len() >= 5), b"+OK\r\n");
        let (after, after_me) = (info(c).stats, info(me).stats);
        assert_eq!(after.batches, before.batches + 1, "core {c}: {after:?}");
        assert!(after.write_ns > before.write_ns && after.write_max_ns > 0, "core {c}: {after:?}");
        if storage::volatile_cache() {
            assert!(after.flush_ns > before.flush_ns && after.flush_max_ns > 0, "core {c}: {after:?}");
        }
        let at_least = held.as_nanos() as u64;
        if c == me {
            assert_eq!(after.local_waits, before.local_waits + 1, "core {c}: {after:?}");
            assert!(after.local_wait_ns - before.local_wait_ns >= at_least, "core {c}: {after:?}");
            assert_eq!(after.remote_waits, before.remote_waits, "core {c}: {after:?}");
        } else {
            assert_eq!(after.remote_waits, before.remote_waits + 1, "core {c}: {after:?}");
            assert!(after.remote_wait_ns - before.remote_wait_ns >= at_least, "core {c}: {after:?}");
            // The forwarded request's slot on this core carries no tag: no local wait here.
            assert_eq!(after_me.local_waits, before_me.local_waits, "core {me}: {after_me:?}");
        }
        run_on(c, report_here, 0).expect("run_on");
        let reported = info(c).stats;
        assert_eq!((reported.write_max_ns, reported.flush_max_ns), (0, 0), "core {c}: {reported:?}");
        assert_eq!((reported.write_ns, reported.flush_ns), (after.write_ns, after.flush_ns), "core {c}");
    }
}

/// A full log refuses every write with `-ERR WAL full` and changes nothing; reads keep working; after a restart the
/// state is the one before.
#[test_case]
fn wal_a_full_log_refuses_writes_and_changes_nothing() {
    let _s = Session::start();
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 2, "wal-full");
        assert_eq!(ask(&cmd(&[b"SET", &k[0], b"old"]), 1), b"+OK\r\n");
        FULL[c].store(true, Ordering::SeqCst);
        let full = b"-ERR WAL full: write refused\r\n";
        let mut input = Vec::new();
        input.extend(cmd(&[b"SET", &k[0], b"new"]));
        input.extend(cmd(&[b"APPEND", &k[0], b"x"]));
        input.extend(cmd(&[b"SET", &k[1], b"x", b"NX"]));
        input.extend(cmd(&[b"INCR", &k[1]]));
        input.extend(cmd(&[b"DEL", &k[0]]));
        input.extend(cmd(&[b"GET", &k[0]]));
        input.extend(cmd(&[b"DEL", &k[1]]));
        let want = [full.repeat(5), bulk(b"old"), b":0\r\n".to_vec()].concat();
        assert_eq!(ask(&input, 8), want, "core {c}");
        let i = info(c);
        assert_eq!(i.stats.full, 5, "core {c}: {i:?}");
        FULL[c].store(false, Ordering::SeqCst);
        recover(c);
        assert_eq!(get(&k[0]), bulk(b"old"));
        assert_eq!(get(&k[1]), b"$-1\r\n");
    }
}

/// A failed log write: the write (and a read that saw it) gets `-ERR WAL I/O error`, every later write too; the core
/// acknowledges nothing more. After a restart the failed write is not there.
#[test_case]
fn wal_an_io_error_refuses_writes_until_restart() {
    let _s = Session::start();
    let me = get_cpu_id();
    let io = b"-ERR WAL I/O error: not durable\r\n";
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 2, "wal-io");
        assert_eq!(ask(&cmd(&[b"SET", &k[0], b"old"]), 1), b"+OK\r\n");
        FAIL_NEXT[c].store(true, Ordering::SeqCst);
        assert_eq!(ask(&cmd(&[b"SET", &k[0], b"new"]), 1), io, "core {c}");
        let i = info(c);
        assert!(i.failed && !i.running, "core {c}: {i:?}");
        assert_eq!(ask(&cmd(&[b"SET", &k[1], b"x"]), 1), io, "core {c}");
        // It saw the write that failed.
        assert_eq!(ask(&cmd(&[b"GET", &k[0]]), 1), io, "core {c}");
        recover(c);
        assert!(!info(c).failed);
        assert_eq!(get(&k[0]), bulk(b"old"), "core {c}");
        assert_eq!(get(&k[1]), b"$-1\r\n", "core {c}");
        assert_eq!(ask(&cmd(&[b"SET", &k[1], b"y"]), 1), b"+OK\r\n");
    }
}

/// Reads core `c`'s superblock page.
fn read_super_page(c: usize) -> Vec<u8> {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `Vec<u8>`, which it reads only after `run_on` returned.
        let out = unsafe { &mut *(arg as *mut Vec<u8>) };
        let d = disk().expect("disk");
        let mut p = [Some(dma::alloc(SizeClass::Block).expect("page"))];
        block_on(d.read(0, (superblock::SUPER_BYTES / d.block_size() as usize) as u64, &mut p)).expect("read");
        out.extend_from_slice(p[0].as_ref().map(DmaBuf::as_bytes).expect("page"));
        1
    }
    let mut out = Vec::new();
    run_on(c, on, &mut out as *mut Vec<u8> as usize).expect("run_on");
    out
}

/// Writes core `c`'s superblock page.
fn write_super_page(c: usize, bytes: &[u8]) {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's slice, alive until `run_on` returned.
        let bytes = unsafe { &*(arg as *const &[u8]) };
        let d = disk().expect("disk");
        let mut page = dma::alloc(SizeClass::Block).expect("page");
        page.as_bytes_mut()[..bytes.len()].copy_from_slice(bytes);
        let mut p = [Some(page)];
        block_on(d.write(0, (superblock::SUPER_BYTES / d.block_size() as usize) as u64, &mut p)).expect("write");
        block_on(storage::flush_shared()).expect("flush");
        1
    }
    run_on(c, on, &bytes as *const &[u8] as usize).expect("run_on");
}

fn plans(p: &Prepared) -> Vec<Plan> {
    match p {
        Prepared::Off => Vec::new(),
        Prepared::On { slots, .. } => slots.iter().map(|s| s.plan().expect("a plan per core")).collect(),
    }
}

/// The boot's decision over real superblocks: formatted ranges recover with their seed; a corrupt superblock or one with
/// another seed is refused, and the refusal writes nothing; a mix of blank and formatted ranges finishes the format;
/// all blank formats; no storage refuses.
#[test_case]
fn wal_boot_decides_from_the_superblocks_and_a_refusal_writes_nothing() {
    let s = Session::start();
    let cores = cpu_count();
    let pages: Vec<Vec<u8>> = (0..cores).map(read_super_page).collect();
    for (c, p) in pages.iter().enumerate() {
        let Found::Valid(sb) = superblock::decode(wal::crc(), p) else { panic!("core {c}: not formatted") };
        assert_eq!((sb.core as usize, sb.cores as usize, sb.seed), (c, cores, seed()));
    }
    // All valid: recover, with the disk's seed.
    let p = wal::prepare(true).expect("prepare");
    let Prepared::On { seed: got, .. } = &p else { panic!("off") };
    assert_eq!(*got, seed());
    assert!(plans(&p).iter().all(|p| matches!(p, Plan::Recover(_))));
    let refused = |what: &str| {
        let before: Vec<Vec<u8>> = (0..cores).map(read_super_page).collect();
        assert!(wal::prepare(true).is_err(), "{what}: not refused");
        let after: Vec<Vec<u8>> = (0..cores).map(read_super_page).collect();
        assert!(before == after, "{what}: a refusal wrote a superblock");
    };
    let victim = cores - 1;
    // A flipped bit.
    let mut bad = pages[victim].clone();
    bad[40] ^= 4;
    write_super_page(victim, &bad);
    refused("corrupt");
    // Valid, but another seed.
    let Found::Valid(sb) = superblock::decode(wal::crc(), &pages[victim]) else { unreachable!() };
    let other = Superblock::new(sb.geometry(), sb.seed ^ 1, sb.log_id).expect("superblock");
    let mut foreign = vec![0u8; superblock::SUPER_BYTES];
    other.encode(wal::crc(), &mut foreign);
    write_super_page(victim, &foreign);
    refused("another seed");
    // Blank next to formatted ones: a format to finish, with their seed (deciding writes nothing).
    // (Its log region's first sector and its manifest blank too, as after a format: earlier tests wrote logs and
    // committed flushes there.)
    let blank = vec![0u8; superblock::SUPER_BYTES];
    log_sector(victim, 0, &mut vec![0u8; 4096], true);
    blank_manifest(victim);
    write_super_page(victim, &blank);
    let p = wal::prepare(true).expect("prepare");
    let Prepared::On { seed: got, .. } = &p else { panic!("off") };
    assert_eq!(*got, seed());
    let want: Vec<Plan> = (0..cores)
        .map(|c| {
            if c == victim {
                Plan::FinishFormat { seed: seed() }
            } else {
                match superblock::decode(wal::crc(), &pages[c]) {
                    Found::Valid(sb) => Plan::Formatted(sb),
                    other => panic!("{other:?}"),
                }
            }
        })
        .collect();
    assert_eq!(plans(&p), want);
    assert_eq!(read_super_page(victim), blank, "deciding wrote a superblock");
    // All blank: format, with a fresh seed.
    for c in 0..cores {
        write_super_page(c, &blank);
    }
    let p = wal::prepare(true).expect("prepare");
    assert!(plans(&p).iter().all(|p| matches!(p, Plan::Format { .. })), "{:?}", plans(&p));
    // Off: no disk needed.
    assert!(matches!(wal::prepare(false), Ok(Prepared::Off)));
    drop(s);
    assert!(wal::prepare(true).is_err(), "no storage: not refused");
}

/// Durability off (the test binary's default between sessions): nothing is tagged, nothing waits, no log runs.
#[test_case]
fn wal_off_tags_nothing() {
    setup();
    assert!(!wal::on());
    let me = get_cpu_id();
    HOLD[me].store(true, Ordering::SeqCst);
    let k = keys_of(me, 1, "wal-off");
    assert_eq!(
        ask(&[cmd(&[b"SET", &k[0], b"v"]), cmd(&[b"GET", &k[0]])].concat(), 3),
        [b"+OK\r\n".to_vec(), bulk(b"v")].concat()
    );
    assert_eq!(wal::tag(), 0);
    HOLD[me].store(false, Ordering::SeqCst);
    assert!(wal::inspect(|i| i.running).is_none_or(|r| !r), "a committer runs with durability off");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): backpressure, pipelining across cores, I/O errors with replies pending, a torn tail on
// the disk, replay over the memory cap.

/// One client connection of a multi-connection test: its pipe, the input still to feed and the reply bytes so far.
pub(super) struct Client {
    conn: Conn,
    pipe: MemPipe,
    input: Vec<u8>,
    fed: usize,
    pub(super) out: Vec<u8>,
}

impl Client {
    pub(super) fn new(input: Vec<u8>) -> Client {
        // 64 KiB: the heap is shared by every test.
        Client { conn: Conn::new(cpu_count()), pipe: MemPipe::new(1 << 16, usize::MAX), input, fed: 0, out: Vec::new() }
    }

    /// A client with a receive ring of only 4 KiB: for small commands.
    pub(super) fn small(input: Vec<u8>) -> Client {
        Client { conn: Conn::new(cpu_count()), pipe: MemPipe::new(4096, usize::MAX), input, fed: 0, out: Vec::new() }
    }

    fn all_fed(&self) -> bool {
        self.fed == self.input.len()
    }
}

/// `passes` reactor passes over every client (one `Shared`, as one core's server).
pub(super) fn drive(clients: &mut [Client], sh: &mut Shared, passes: usize) {
    block_on(async {
        for _ in 0..passes {
            for c in clients.iter_mut() {
                c.fed += c.pipe.feed(&c.input[c.fed..]);
                if c.all_fed() && !c.input.is_empty() {
                    // Fed: the heap is shared and the large inputs are megabytes.
                    c.input = Vec::new();
                    c.fed = 0;
                }
                c.conn.poll(&mut c.pipe, sh);
                c.out.append(&mut c.pipe.tx);
            }
            sh.flush_releases();
            YieldNow(false).await;
        }
    })
}

/// Drives the clients until `done` holds (checked between rounds of passes, outside `block_on`); panics after 30 s.
pub(super) fn drive_until(
    clients: &mut [Client],
    sh: &mut Shared,
    what: &str,
    mut done: impl FnMut(&[Client]) -> bool,
) {
    let deadline = crate::time::now() + crate::time::Duration::from_secs(30);
    loop {
        drive(clients, sh, 20);
        if done(clients) {
            return;
        }
        assert!(crate::time::now() < deadline, "wal test: timed out waiting for {what}: {:?}", info_all());
    }
}

/// Core `c`'s job counters.
pub(super) fn jobs_stats(c: usize) -> crate::kv::jobs::JobStats {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `JobStats`, alive and not otherwise used until `run_on` returned.
        unsafe { *(arg as *mut crate::kv::jobs::JobStats) = crate::kv::jobs::stats() };
        0
    }
    let mut out = crate::kv::jobs::JobStats::default();
    run_on(c, on, &mut out as *mut crate::kv::jobs::JobStats as usize).expect("run_on");
    out
}

/// Every core's log state (for failure messages).
fn info_all() -> Vec<WalInfo> {
    (0..cpu_count()).map(info).collect()
}

/// The loans of `key`'s value on its owner `c` (`usize::MAX`: no such key).
fn loans_of(c: usize, key: &[u8]) -> usize {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `&[u8]`, alive until `run_on` returned.
        let key = unsafe { *(arg as *const &[u8]) };
        let h = crate::kv::hasher().hash(key);
        crate::kv::with_store(|s| s.active().get(h, key).map_or(u64::MAX, |v| v.loans() as u64)).unwrap_or(u64::MAX)
    }
    run_on(c, on, &key as *const &[u8] as usize).expect("run_on") as usize
}

/// Waits until `key`'s value on core `c` has no loan (the requester's `KV_RELEASE` arrived), driving the clients.
fn wait_unlent(clients: &mut [Client], sh: &mut Shared, c: usize, key: &[u8]) {
    drive_until(clients, sh, "the loans to come back", |_| loans_of(c, key) == 0);
}

/// Bytes of a value long enough that two of them never fit one batch: the second write is `Busy` while the first
/// waits.
pub(super) fn half_batch() -> usize {
    let cap = wal::BATCH_SECTORS as usize * (::wal::superblock::WAL_SECTOR as usize - ::wal::SECTOR_HEADER_LEN);
    cap / 2 + 4096
}

/// Byte `i` of the large value `tag`.
fn pattern(tag: u8, i: usize) -> u8 {
    (i as u8).wrapping_mul(31) ^ (i >> 12) as u8 ^ tag
}

/// `SET key <half_batch() bytes of pattern tag>`, built in place (one allocation: the heap is shared).
pub(super) fn big_set(key: &[u8], tag: u8) -> Vec<u8> {
    let n = half_batch();
    let mut v = alloc::format!("*3\r\n$3\r\nSET\r\n${}\r\n", key.len()).into_bytes();
    v.extend_from_slice(key);
    v.extend_from_slice(alloc::format!("\r\n${n}\r\n").as_bytes());
    v.reserve(n + 2);
    v.extend((0..n).map(|i| pattern(tag, i)));
    v.extend_from_slice(b"\r\n");
    v
}

/// Whether core `c` holds `key` = the large value `tag` (compared in place).
pub(super) fn holds_big(c: usize, key: &[u8], tag: u8) -> bool {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `(&[u8], u8)`, alive until `run_on` returned.
        let &(key, tag) = unsafe { &*(arg as *const (&[u8], u8)) };
        let h = crate::kv::hasher().hash(key);
        let same = crate::kv::with_store(|s| {
            s.active().get(h, key).is_some_and(|v| {
                v.len() == half_batch() && v.as_slice().iter().enumerate().all(|(i, &b)| b == pattern(tag, i))
            })
        });
        u64::from(same == Some(true))
    }
    let arg = (key, tag);
    run_on(c, on, &arg as *const (&[u8], u8) as usize).expect("run_on") == 1
}

/// Remote backpressure (`Room::Busy`): with the owner's committer held, a write that does not fit the active batch is
/// queued unexecuted, and every later request to that core (other connections included) queues behind it, unanswered.
/// Once the committer runs, the queue runs in arrival order (a GET behind the stalled SET sees it), each answer waits
/// for its own batch, every reply comes out in order, the lent values go back, and a restart recovers exactly that.
#[test_case]
fn wal_remote_backpressure_queues_in_order_and_runs_after_the_batch() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let k = keys_of(c, 5, "wal-bp");
    let (ka, kb, kc1, kc2, kl) = (&k[0], &k[1], &k[2], &k[3], &k[4]);
    let vl = [b'L'; 100];
    assert_eq!(ask(&cmd(&[b"SET", kl, &vl]), 1), b"+OK\r\n");
    HOLD[c].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(big_set(ka, 1))];
    drive_until(&mut cl, &mut sh, "A's write to be held", |cl| cl[0].all_fed() && info(c).held == 1);
    let i = info(c);
    assert_eq!((i.stalled, i.pending_records, i.in_flight), (0, 1, false), "{i:?}");
    cl.push(Client::new(big_set(kb, 2)));
    drive_until(&mut cl, &mut sh, "B's write to stall", |cl| cl[1].all_fed() && info(c).stalled == 1);
    let mut input = Vec::new();
    input.extend(cmd(&[b"SET", kc1, b"v1"]));
    input.extend(cmd(&[b"INCR", kc2]));
    // Behind B's stalled SET: it sees it.
    input.extend(cmd(&[b"STRLEN", kb]));
    input.extend(cmd(&[b"GET", kl]));
    input.extend(cmd(&[b"APPEND", kc1, b"x"]));
    input.extend(cmd(&[b"GET", kc1]));
    input.extend(cmd(&[b"DEL", ka]));
    cl.push(Client::new(input));
    drive_until(&mut cl, &mut sh, "C's pipeline to stall", |_| info(c).stalled == 8);
    // Nothing escapes while the committer is held, however long.
    drive(&mut cl, &mut sh, 300);
    for (n, client) in cl.iter().enumerate() {
        assert!(client.out.is_empty(), "client {n} answered while its owner's batch waited: {:?}", client.out);
    }
    let i = info(c);
    assert_eq!((i.held, i.stalled, i.pending_records), (9, 8, 1), "{i:?}");
    assert!(i.stats.stalled >= 8 && i.appended > i.durable, "{i:?}");
    // The stalled GETs have not run: nothing was lent.
    assert_eq!(loans_of(c, kl), 0);
    HOLD[c].store(false, Ordering::SeqCst);
    run_on(c, kick_here, 0).expect("run_on");
    let want_c = [
        b"+OK\r\n".to_vec(),
        b":1\r\n".to_vec(),
        alloc::format!(":{}\r\n", half_batch()).into_bytes(),
        bulk(&vl),
        b":3\r\n".to_vec(),
        bulk(b"v1x"),
        b":1\r\n".to_vec(),
    ]
    .concat();
    drive_until(&mut cl, &mut sh, "every reply", |cl| {
        cl[0].out.len() >= 5 && cl[1].out.len() >= 5 && cl[2].out.len() >= want_c.len()
    });
    assert_eq!(cl[0].out, b"+OK\r\n");
    assert_eq!(cl[1].out, b"+OK\r\n");
    assert_eq!(
        alloc::string::String::from_utf8_lossy(&cl[2].out),
        alloc::string::String::from_utf8_lossy(&want_c),
        "C's replies"
    );
    let i = info(c);
    assert_eq!((i.held, i.stalled, i.pending_records, i.durable), (0, 0, 0, i.appended), "{i:?}");
    assert!(i.stats.batches >= 2, "{i:?}");
    wait_unlent(&mut cl, &mut sh, c, kl);
    drop(cl);
    recover(c);
    assert_eq!(get(ka), b"$-1\r\n");
    assert!(holds_big(c, kb, 2), "B's value after the restart");
    assert_eq!(get(kc1), bulk(b"v1x"));
    assert_eq!(get(kc2), bulk(b"1"));
    assert_eq!(get(kl), bulk(&vl));
}

/// Local backpressure: on the connection's own core, a write that does not fit the batch is left in the socket (a
/// linearized request in its buffer) and parsed again once the batch is written; both replies come out in order.
#[test_case]
fn wal_local_backpressure_leaves_the_request_for_a_later_pass() {
    let _s = Session::start();
    let me = get_cpu_id();
    let k = keys_of(me, 3, "wal-lbp");
    HOLD[me].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(big_set(&k[0], 3))];
    drive_until(&mut cl, &mut sh, "A's write to be appended", |cl| cl[0].all_fed() && info(me).pending_records == 1);
    let mut input = big_set(&k[1], 4);
    input.extend(cmd(&[b"SET", &k[2], b"after"]));
    cl.push(Client::new(input));
    drive_until(&mut cl, &mut sh, "B's write to be busy", |cl| cl[1].all_fed() && info(me).stats.local_busy > 0);
    drive(&mut cl, &mut sh, 200);
    let i = info(me);
    assert_eq!(i.pending_records, 1, "B ran (or A was lost): {i:?}");
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered before durable");
    HOLD[me].store(false, Ordering::SeqCst);
    wal::kick_here();
    drive_until(&mut cl, &mut sh, "both replies", |cl| cl[0].out.len() >= 5 && cl[1].out.len() >= 10);
    assert_eq!(cl[0].out, b"+OK\r\n");
    assert_eq!(cl[1].out, b"+OK\r\n+OK\r\n");
    drop(cl);
    recover(me);
    assert!(holds_big(me, &k[0], 3) && holds_big(me, &k[1], 4), "the values after the restart");
    assert_eq!(get(&k[2]), bulk(b"after"));
}

/// The same with an MSET of many arguments that arrived over several takes (its parse was resumed): whole in its
/// buffer, it is parsed again on each pass while the log is busy, runs once, and the next large request of the
/// connection starts from nothing.
#[test_case]
fn wal_local_backpressure_retries_a_resumed_request_of_many_arguments() {
    const PAIRS: usize = 200;
    let _s = Session::start();
    let me = get_cpu_id();
    let k = keys_of(me, 1 + 2 * PAIRS, "wal-lbpm");
    let (first, second) = k[1..].split_at(PAIRS);
    let mset = |keys: &[Vec<u8>], len: usize, tag: u8| -> (Vec<u8>, Vec<Vec<u8>>) {
        let values: Vec<Vec<u8>> =
            (0..keys.len()).map(|p| (0..len).map(|i| pattern(tag, i * 7 + p * 13)).collect()).collect();
        let mut args: Vec<&[u8]> = vec![b"MSET"];
        keys.iter().zip(&values).for_each(|(k, v)| args.extend([k.as_slice(), v]));
        (cmd(&args), values)
    };
    let (mut input, v1) = mset(first, half_batch() / PAIRS, 5);
    let (next, v2) = mset(second, 500, 6);
    assert!(next.len() > 1 << 16, "the second is linearized too");
    input.extend(next);
    HOLD[me].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(big_set(&k[0], 3))];
    drive_until(&mut cl, &mut sh, "A's write to be appended", |cl| cl[0].all_fed() && info(me).pending_records == 1);
    let before = sh.stats;
    cl.push(Client::new(input));
    drive_until(&mut cl, &mut sh, "the MSET to be busy", |_| info(me).stats.local_busy > 0);
    let parses = sh.stats.lin_parses;
    assert!(parses - before.lin_parses > 3, "it did not arrive over several takes");
    drive(&mut cl, &mut sh, 200);
    assert!(sh.stats.lin_parses > parses, "it was not retried");
    assert_eq!(sh.stats.linearized, before.linearized + 1);
    assert_eq!(info(me).pending_records, 1, "the MSET ran (or A was lost)");
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered before durable");
    HOLD[me].store(false, Ordering::SeqCst);
    wal::kick_here();
    drive_until(&mut cl, &mut sh, "every reply", |cl| cl[0].out.len() >= 5 && cl[1].out.len() >= 10);
    assert_eq!(cl[0].out, b"+OK\r\n");
    assert_eq!(cl[1].out, b"+OK\r\n+OK\r\n");
    assert_eq!(sh.stats.linearized, before.linearized + 2);
    drop(cl);
    recover(me);
    for (keys, values) in [(first, &v1), (second, &v2)] {
        for (k, v) in keys.iter().zip(values) {
            assert!(get(k) == bulk(v), "a value after the restart");
        }
    }
}

/// One pipeline over keys of every core with every committer held: no reply comes out. The cores are then released
/// one at a time out of pipeline order: the output is always exactly the replies up to the first one whose core (or,
/// for the multi-key DEL, any core) is still held.
#[test_case]
fn wal_a_pipeline_across_cores_never_gets_a_reply_before_it_is_durable() {
    let _s = Session::start();
    let cores = cpu_count();
    let me = get_cpu_id();
    // The connection's own core first: its local replies are gated by their slot's tag alone (nothing before them).
    let order: Vec<usize> = (0..cores).map(|i| (me + i) % cores).collect();
    let keys: Vec<Vec<u8>> = order.iter().map(|&c| keys_of(c, 1, "wal-pipe").remove(0)).collect();
    let mut input = Vec::new();
    // (reply, cores it needs durable)
    let mut want: Vec<(Vec<u8>, Vec<usize>)> = Vec::new();
    for (i, (&c, k)) in order.iter().zip(&keys).enumerate() {
        let v = alloc::format!("value-{i}-{}", "z".repeat(40));
        input.extend(cmd(&[b"SET", k, v.as_bytes()]));
        want.push((b"+OK\r\n".to_vec(), vec![c]));
        input.extend(cmd(&[b"GET", k]));
        want.push((bulk(v.as_bytes()), vec![c]));
    }
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    del.extend(keys.iter().map(|k| k.as_slice()));
    input.extend(cmd(&del));
    want.push((alloc::format!(":{cores}\r\n").into_bytes(), order.clone()));
    for hold in &HOLD[..cores] {
        hold.store(true, Ordering::SeqCst);
    }
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(input)];
    drive_until(&mut cl, &mut sh, "every write appended", |cl| {
        cl[0].all_fed() && (0..cores).all(|c| info(c).pending_records == 2)
    });
    drive(&mut cl, &mut sh, 200);
    assert!(cl[0].out.is_empty(), "replied before anything was durable: {:?}", cl[0].out);
    // Out of pipeline order: the second core first, then the first, then the rest from the end.
    let mut release = vec![order[1], order[0]];
    release.extend(order[2..].iter().rev());
    let mut released: Vec<usize> = Vec::new();
    for &c in &release {
        HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_here, 0).expect("run_on");
        released.push(c);
        let ready = want.iter().take_while(|(_, needs)| needs.iter().all(|n| released.contains(n))).count();
        let prefix: Vec<u8> = want[..ready].iter().flat_map(|(r, _)| r.clone()).collect();
        drive_until(&mut cl, &mut sh, "the released core's batch", |cl| {
            let i = info(c);
            i.durable == i.appended && cl[0].out.len() >= prefix.len()
        });
        // More passes: nothing beyond the prefix escapes.
        drive(&mut cl, &mut sh, 100);
        assert_eq!(
            alloc::string::String::from_utf8_lossy(&cl[0].out),
            alloc::string::String::from_utf8_lossy(&prefix),
            "after releasing cores {released:?}"
        );
        for &h in order.iter().filter(|h| !released.contains(h)) {
            let i = info(h);
            assert!(i.appended > i.durable, "core {h} is held, yet durable: {i:?}");
        }
    }
    assert_eq!(cl[0].out.len(), want.iter().map(|(r, _)| r.len()).sum::<usize>(), "not every reply came out");
}

/// An I/O error while replies are held (remote and local writes, reads that saw them with lent values, a stalled
/// write and a request behind it): every one of them is answered `-ERR WAL I/O error`, none `+OK`; the loans go back;
/// a restart has none of the failed writes.
#[test_case]
fn wal_an_io_error_with_replies_held_releases_none_of_them() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let io = b"-ERR WAL I/O error: not durable\r\n".to_vec();
    let rk = keys_of(c, 4, "wal-ioh");
    let lk = keys_of(me, 2, "wal-iol");
    let vl = [b'V'; 100];
    assert_eq!(ask(&[cmd(&[b"SET", &rk[0], &vl]), cmd(&[b"SET", &lk[0], &vl])].concat(), 2), b"+OK\r\n+OK\r\n");
    for h in [me, c] {
        HOLD[h].store(true, Ordering::SeqCst);
    }
    let mut sh = Shared::new();
    // Remote: a small write, a lent read that saw it, a large write, a second large one (stalls), a read behind it.
    let mut cl = vec![
        Client::new(cmd(&[b"SET", &rk[1], b"lost"])),
        Client::new(cmd(&[b"GET", &rk[0]])),
        Client::new(big_set(&rk[2], 5)),
    ];
    drive_until(&mut cl, &mut sh, "three held", |cl| cl.iter().all(Client::all_fed) && info(c).held == 3);
    cl.push(Client::new(big_set(&rk[3], 6)));
    drive_until(&mut cl, &mut sh, "a stalled write", |_| info(c).stalled == 1);
    cl.push(Client::new(cmd(&[b"GET", &rk[1]])));
    drive_until(&mut cl, &mut sh, "a request behind it", |_| info(c).stalled == 2);
    assert_eq!(loans_of(c, &rk[0]), 1, "the held GET holds a loan");
    // Local: a write and a lent read that saw it.
    cl.push(Client::new(cmd(&[b"SET", &lk[1], b"lost"])));
    cl.push(Client::new(cmd(&[b"GET", &lk[0]])));
    drive_until(&mut cl, &mut sh, "the local pair", |cl| {
        cl[5].all_fed() && cl[6].all_fed() && loans_of(me, &lk[0]) == 1
    });
    drive(&mut cl, &mut sh, 100);
    assert!(cl.iter().all(|c| c.out.is_empty()), "answered before durable");
    for h in [me, c] {
        FAIL_NEXT[h].store(true, Ordering::SeqCst);
        HOLD[h].store(false, Ordering::SeqCst);
    }
    run_on(c, kick_here, 0).expect("run_on");
    wal::kick_here();
    drive_until(&mut cl, &mut sh, "every error", |cl| cl.iter().all(|c| c.out.len() >= io.len()));
    drive(&mut cl, &mut sh, 50);
    for (n, client) in cl.iter().enumerate() {
        assert_eq!(
            alloc::string::String::from_utf8_lossy(&client.out),
            alloc::string::String::from_utf8_lossy(&io),
            "client {n}"
        );
    }
    for h in [me, c] {
        let i = info(h);
        assert!(i.failed && !i.running && i.held == 0, "core {h}: {i:?}");
    }
    wait_unlent(&mut cl, &mut sh, c, &rk[0]);
    wait_unlent(&mut cl, &mut sh, me, &lk[0]);
    recover(c);
    recover(me);
    assert_eq!(get(&rk[0]), bulk(&vl));
    assert_eq!(get(&lk[0]), bulk(&vl));
    for k in [&rk[1], &rk[2], &rk[3], &lk[1]] {
        assert_eq!(get(k), b"$-1\r\n", "{}: a failed write survived", alloc::string::String::from_utf8_lossy(k));
    }
}

/// Recovers core `c`'s log (as `recover`) and returns what recovery found.
fn recover_full(c: usize) -> ::wal::Recovered {
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `Option<Recovered>`, which it reads only after `run_on` returned.
        let out = unsafe { &mut *(arg as *mut Option<::wal::Recovered>) };
        match wal::restart_here(None) {
            Ok(r) => *out = Some(r.wal),
            Err(e) => {
                error!("wal test: CPU {}: recovery: {e:?}", get_cpu_id());
            }
        }
        1
    }
    let mut out = None;
    run_on(c, on, &mut out as *mut Option<::wal::Recovered> as usize).expect("run_on");
    out.unwrap_or_else(|| panic!("CPU {c}: recovery failed (see the serial log)"))
}

/// Reads (`write: false`) or writes log sector `seq` of core `c` (one 4 KiB page; slot = seq on a fresh log).
fn log_sector(c: usize, seq: u64, page: &mut Vec<u8>, write: bool) {
    struct Arg<'a> {
        seq: u64,
        page: &'a mut Vec<u8>,
        write: bool,
    }
    fn on(arg: usize) -> u64 {
        // SAFETY: `arg` is the caller's `Arg`, alive until `run_on` returned.
        let a = unsafe { &mut *(arg as *mut Arg<'_>) };
        let d = disk().expect("disk");
        let sb = wal::inspect(|i| i.sb).expect("a log");
        assert!(a.seq < sb.wal_sectors(), "the log wrapped");
        let per = u64::from(sb.wal_sector / sb.block_size);
        let lba = sb.wal_start + a.seq * per;
        let mut p = [Some(dma::alloc(SizeClass::Block).expect("page"))];
        if a.write {
            p[0].as_mut().expect("page").as_bytes_mut().copy_from_slice(a.page);
            block_on(d.write(lba, per, &mut p)).expect("write");
            block_on(storage::flush_shared()).expect("flush");
        } else {
            block_on(d.read(lba, per, &mut p)).expect("read");
            a.page.clear();
            a.page.extend_from_slice(p[0].as_ref().expect("page").as_bytes());
        }
        1
    }
    let mut a = Arg { seq, page, write };
    run_on(c, on, &mut a as *mut Arg<'_> as usize).expect("run_on");
}

/// Zeroes the first page of both manifest halves of core `c` (an earlier test's flushes may have committed there).
fn blank_manifest(c: usize) {
    fn on(_: usize) -> u64 {
        let d = disk().expect("disk");
        let sb = wal::inspect(|i| i.sb).expect("a log");
        let l = superblock::layout(sb.geometry()).expect("layout");
        let per = u64::from(sb.wal_sector / sb.block_size);
        for lba in [l.manifest.start, l.manifest.start + l.manifest.blocks / 2] {
            let mut p = [Some(dma::alloc(SizeClass::Block).expect("page"))];
            p[0].as_mut().expect("page").as_bytes_mut().fill(0);
            block_on(d.write(lba, per, &mut p)).expect("write");
        }
        block_on(storage::flush_shared()).expect("flush");
        1
    }
    run_on(c, on, 0).expect("run_on");
}

/// A torn batch on the disk (the middle sector of the last batch damaged, the sectors after it intact): recovery drops
/// that batch, reports its leftovers, and the first batch written after it pads over them (it ends exactly where the
/// torn batch ended); a second recovery finds the new write, not the torn one, and no corruption.
#[test_case]
fn wal_a_torn_batch_is_dropped_and_padded_over() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let k = keys_of(c, 3, "wal-torn");
    assert_eq!(ask(&cmd(&[b"SET", &k[0], b"before"]), 1), b"+OK\r\n");
    let s0 = info(c).next.seq;
    let torn: Vec<u8> = (0..24 << 10).map(|i| i as u8).collect();
    assert_eq!(ask(&cmd(&[b"SET", &k[1], &torn]), 1), b"+OK\r\n");
    let s1 = info(c).next.seq;
    assert!(s1 - s0 >= 4, "the batch has {} sectors", s1 - s0);
    let mut page = Vec::new();
    log_sector(c, s0 + 1, &mut page, false);
    page[2048] ^= 0x40;
    log_sector(c, s0 + 1, &mut page, true);
    let r = recover_full(c);
    assert_eq!((r.next.seq, r.pad_through), (s0, Some(s1 - 1)), "{r:?}");
    assert_eq!(get(&k[0]), bulk(b"before"));
    assert_eq!(get(&k[1]), b"$-1\r\n", "a torn batch's record was replayed");
    // The committer pads over the leftovers at once (a batch of padding alone), before any write.
    let deadline = crate::time::now() + crate::time::Duration::from_secs(10);
    while info(c).next.seq == s0 {
        assert!(crate::time::now() < deadline, "no padding batch: {:?}", info(c));
    }
    let i = info(c);
    assert_eq!(i.next.seq, s1, "the first batch after the torn one must pad through its leftovers: {i:?}");
    assert_eq!(i.next.next_lsn, r.next.next_lsn, "padding holds no record: {i:?}");
    assert_eq!(ask(&cmd(&[b"SET", &k[2], b"after"]), 1), b"+OK\r\n");
    assert_eq!(ask(&cmd(&[b"APPEND", &k[2], b"!"]), 1), b":6\r\n");
    assert_eq!(info(c).next.seq, s1 + 2);
    let r = recover_full(c);
    assert_eq!((r.next.seq, r.pad_through), (s1 + 2, None), "{r:?}");
    assert_eq!(get(&k[0]), bulk(b"before"));
    assert_eq!(get(&k[1]), b"$-1\r\n");
    assert_eq!(get(&k[2]), bulk(b"after!"));
}

/// A log holding more than the store's memory cap: recovery refuses (an error, the committer not started), never
/// replays a prefix and serves; with the cap back, the same log recovers in full (the refusal wrote nothing).
#[test_case]
fn wal_replay_over_the_memory_cap_refuses_instead_of_dropping() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let k = keys_of(c, 4, "wal-cap");
    let v = [b'c'; 1024];
    for key in &k {
        assert_eq!(ask(&cmd(&[b"SET", key, &v]), 1), b"+OK\r\n");
    }
    let before = info(c);
    assert_eq!(before.stats.records, 4, "{before:?}");
    // Replay holds up to `1 + MAX_FROZEN` caps of records (the frozen stores' records too): 5 · 600 bytes hold
    // fewer than the four 1 KiB values.
    let old = crate::kv::set_memory_cap(c, 600);
    assert_ne!(old, 0);
    let r = run_on(c, recover_here, 0).expect("run_on");
    assert_eq!(r, u64::MAX, "recovery replayed {r} records into a store too small for them");
    fn has_log(_: usize) -> u64 {
        u64::from(wal::inspect(|i| i.running).is_some())
    }
    assert_eq!(run_on(c, has_log, 0).expect("run_on"), 0, "a log started after a refused recovery");
    crate::kv::set_memory_cap(c, old);
    assert_eq!(recover(c), 4, "the same log, in full");
    let after = info(c);
    assert_eq!((after.next, after.durable), (before.next, before.durable), "the refusal changed the log");
    for key in &k {
        assert_eq!(get(key), bulk(&v));
    }
}

/// Every core's log formatted again (as `Session::start`), durability on.
fn reformat_all() {
    for c in 0..cpu_count() {
        assert_eq!(run_on(c, format_here, seed() as usize).expect("run_on"), 1, "CPU {c}: format failed");
    }
    wal::set_on(true);
}

/// Every core's log stopped, durability off (the state `kv::init` finds at boot).
fn stop_all() {
    wal::set_on(false);
    for c in 0..cpu_count() {
        run_on(c, stop_here, 0).expect("run_on");
    }
}

/// A format that stopped part way (the first cores formatted, the rest blank: a crash, or a core that failed to start)
/// is finished at the next boot with the formatted cores' seed, and the log works and recovers. A formatted core whose
/// log holds a record, or a blank core whose log region does not start blank, refuses it instead, before any
/// superblock is written.
#[test_case]
fn wal_an_interrupted_format_is_finished() {
    let _s = Session::start();
    let cores = cpu_count();
    let cut = cores / 2;
    let blank = vec![0u8; superblock::SUPER_BYTES];
    let interrupt = || {
        for c in cut..cores {
            log_sector(c, 0, &mut vec![0u8; 4096], true);
            blank_manifest(c);
        }
        stop_all();
        for c in cut..cores {
            write_super_page(c, &blank);
        }
    };
    let blanks_untouched = |what: &str| {
        for c in cut..cores {
            assert!(read_super_page(c) == blank, "{what}: CPU {c}'s superblock was written");
        }
    };
    let prepared = || match wal::prepare(true).expect("prepare") {
        Prepared::On { seed: got, slots } => {
            assert_eq!(got, seed());
            slots
        }
        Prepared::Off => panic!("off"),
    };

    // A formatted core's log holds a record: refused.
    let k0 = keys_of(0, 1, "wal-resume")[0].clone();
    assert_eq!(ask(&cmd(&[b"SET", &k0, b"x"]), 1), b"+OK\r\n");
    interrupt();
    assert!(wal::start(prepared()).is_err(), "a log with a record was finished over");
    blanks_untouched("a record");
    stop_all();
    reformat_all();

    // A blank core's log region starts with a sector of a log: refused.
    let victim = cores - 1;
    interrupt();
    reformat_all();
    log_sector(victim, 0, &mut vec![0x5Au8; 4096], true);
    stop_all();
    for c in cut..cores {
        write_super_page(c, &blank);
    }
    assert!(wal::prepare(true).is_err(), "a range holding a log was to be formatted over");
    blanks_untouched("a log region");
    stop_all();
    reformat_all();

    // Interrupted cleanly: finished.
    interrupt();
    wal::start(prepared()).expect("finish the format");
    assert!(wal::on());
    for c in 0..cores {
        let Found::Valid(sb) = superblock::decode(wal::crc(), &read_super_page(c)) else { panic!("CPU {c}") };
        assert_eq!((sb.core as usize, sb.seed), (c, seed()));
    }
    let k = keys_of(victim, 1, "wal-resumed")[0].clone();
    assert_eq!(ask(&cmd(&[b"SET", &k, b"durable"]), 1), b"+OK\r\n");
    assert_eq!(recover(victim), 1);
    assert_eq!(get(&k), bulk(b"durable"));
}

/// A message kind without a handler: one-way messages of it are only counted by the receiver.
pub(super) const NO_HANDLER: u32 = 15;

/// From core `c`: fills its ring to the boot CPU with one-way messages until it is full; how many went.
pub(super) fn fill_ring_to_bsp(c: usize) -> u64 {
    fn on(_: usize) -> u64 {
        let mut n = 0;
        while crate::mesh::send(0, crate::mesh::Message::new(NO_HANDLER, 0)).is_ok() {
            n += 1;
        }
        n
    }
    run_on(c, on, 0).expect("run_on")
}

/// An answer that finds the ring back to its requester full (only raw `mesh::send` traffic can fill it) is kept and
/// retried (`retry_answers`) until the requester drains the ring; on the failed path too (the error answer).
#[test_case]
fn wal_an_answer_to_a_full_ring_is_retried() {
    assert_eq!(get_cpu_id(), 0, "the boot CPU drains the ring only inside block_on");
    const _: () = assert!(NO_HANDLER < crate::reactor::kinds::COUNT as u32);
    let _s = Session::start();
    let c = 1;
    for (fail, want) in [(false, &b"+OK\r\n"[..]), (true, &b"-ERR WAL I/O error: not durable\r\n"[..])] {
        let k = keys_of(c, 1, if fail { "wal-ring-fail" } else { "wal-ring" }).remove(0);
        HOLD[c].store(true, Ordering::SeqCst);
        FAIL_NEXT[c].store(fail, Ordering::SeqCst);
        let (mut w, mut wsh) = setup();
        let mut pipe = MemPipe::new(4096, usize::MAX);
        let mut out = pump(&mut w, &mut wsh, &mut pipe, &cmd(&[b"SET", &k, b"v"]), 100);
        let deadline = crate::time::now() + crate::time::Duration::from_secs(10);
        while info(c).held == 0 && out.is_empty() {
            assert!(crate::time::now() < deadline, "fail {fail}: the write never reached its owner: {:?}", info(c));
            out = pump(&mut w, &mut wsh, &mut pipe, b"", 10);
        }
        assert!(out.is_empty(), "fail {fail}: answered while held: {out:?}");
        assert_eq!(info(c).held, 1, "fail {fail}");
        // The boot CPU polls its mesh only inside `block_on`: from here until `serve` the ring stays full.
        assert!(fill_ring_to_bsp(c) > 0, "the ring was full already");
        let retries = info(c).stats.answer_retries;
        HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_here, 0).expect("run_on");
        let deadline = crate::time::now() + crate::time::Duration::from_secs(10);
        while info(c).stats.answer_retries == retries {
            assert!(crate::time::now() < deadline, "no answer was refused: {:?}", info(c));
        }
        let i = info(c);
        assert_eq!(i.held, 1, "the refused answer was dropped: {i:?}");
        assert_eq!(i.failed, fail, "{i:?}");
        let before = crate::reactor::unknown_kinds(0);
        assert_eq!(serve(&mut w, &mut wsh, &mut pipe, b"", |o| o.ends_with(b"\r\n")), want, "fail: {fail}");
        assert!(crate::reactor::unknown_kinds(0) > before, "the filler was not drained");
        let i = info(c);
        assert_eq!(i.held, 0, "{i:?}");
        if fail {
            recover(c);
        }
    }
}

/// A multi-key DEL over a key of this core and a key of another, whose local part finds no room in the held batch
/// (`Busy`): nothing of it runs (the other core's key stays) until the batch is written; then it runs once, whole,
/// with the right count, and a restart keeps it.
#[test_case]
fn wal_a_busy_multi_key_del_runs_whole_after_the_batch() {
    let _s = Session::start();
    let me = get_cpu_id();
    let c = (me + 1) % cpu_count();
    let kl = keys_of(me, 2, "wal-delbusy");
    let kr = keys_of(c, 1, "wal-delbusy-r").remove(0);
    assert_eq!(ask(&[cmd(&[b"SET", &kl[1], b"l"]), cmd(&[b"SET", &kr, b"r"])].concat(), 2), b"+OK\r\n+OK\r\n");
    // A local key as long as half a batch (absent): its record bound does not fit beside the held big write.
    let h = crate::kv::hasher();
    let long = (0u32..)
        .map(|i| {
            let mut k = vec![b'q'; half_batch()];
            k[..4].copy_from_slice(&i.to_le_bytes());
            k
        })
        .find(|k| shard::owner(h.hash(k), cpu_count()) == me)
        .expect("a long key of this core");
    HOLD[me].store(true, Ordering::SeqCst);
    let mut sh = Shared::new();
    let mut cl = vec![Client::new(big_set(&kl[0], 5))];
    drive_until(&mut cl, &mut sh, "the big write to be pending", |cl| cl[0].all_fed() && info(me).pending_records == 1);
    let parked = jobs_stats(me).holds_parked;
    cl.push(Client::new(cmd(&[b"DEL", &long, &kr, &kl[1]])));
    // Its local part (first: ascending order) takes its hold and parks.
    drive_until(&mut cl, &mut sh, "the DEL to be busy", |cl| cl[1].all_fed() && jobs_stats(me).holds_parked > parked);
    drive(&mut cl, &mut sh, 100);
    assert!(cl[1].out.is_empty(), "answered while busy: {:?}", cl[1].out);
    assert_ne!(loans_of(c, &kr), usize::MAX, "the remote part ran before the local part had room");
    assert_ne!(loans_of(me, &kl[1]), usize::MAX, "the local part ran while busy");
    HOLD[me].store(false, Ordering::SeqCst);
    wal::kick_here();
    drive_until(&mut cl, &mut sh, "both replies", |cl| cl[0].out.len() >= 5 && cl[1].out.len() >= 4);
    assert_eq!(cl[0].out, b"+OK\r\n");
    assert_eq!(cl[1].out, b":2\r\n");
    drop(cl);
    recover(me);
    recover(c);
    assert_eq!(get(&kr), b"$-1\r\n");
    assert_eq!(get(&kl[1]), b"$-1\r\n");
    assert!(holds_big(me, &kl[0], 5));
}

/// A write over every core (FLUSHALL, a multi-key DEL) walks the cores in ascending order (ADR 0012): with one core's
/// log refusing (full, or failed), that core is unchanged, the cores before it keep their parts (durably), the cores
/// after it are not visited, and the client gets the error.
#[test_case]
fn wal_a_walk_stops_at_a_refused_part() {
    let _s = Session::start();
    let cores = cpu_count();
    let me = get_cpu_id();
    let victim = (me + 1) % cores;
    let keys: Vec<Vec<u8>> = (0..cores).map(|c| keys_of(c, 1, "wal-fan").remove(0)).collect();
    let set_all = || {
        let input: Vec<u8> = keys.iter().flat_map(|k| cmd(&[b"SET", k, b"v"])).collect();
        assert_eq!(ask(&input, cores), b"+OK\r\n".repeat(cores));
    };
    let check = |what: &str| {
        for (c, k) in keys.iter().enumerate() {
            let want = if c >= victim { bulk(b"v") } else { b"$-1\r\n".to_vec() };
            assert_eq!(get(k), want, "{what}: core {c}");
        }
    };
    let mut del: Vec<&[u8]> = vec![b"DEL"];
    del.extend(keys.iter().map(Vec::as_slice));
    for (what, input) in [("FLUSHALL", cmd(&[b"FLUSHALL"])), ("DEL", cmd(&del))] {
        set_all();
        FULL[victim].store(true, Ordering::SeqCst);
        assert_eq!(ask(&input, 1), b"-ERR WAL full: write refused\r\n", "{what}");
        FULL[victim].store(false, Ordering::SeqCst);
        check(what);
        for c in 0..cores {
            recover(c);
        }
        check(what);
    }
    // A failed log: the same, with its error.
    set_all();
    FAIL_NEXT[victim].store(true, Ordering::SeqCst);
    assert_eq!(ask(&[cmd(&[b"SET", &keys[victim], b"v"])].concat(), 1), b"-ERR WAL I/O error: not durable\r\n");
    assert_eq!(ask(&cmd(&[b"FLUSHALL"]), 1), b"-ERR WAL I/O error: not durable\r\n");
    for c in 0..cores {
        recover(c);
    }
    check("FLUSHALL after an I/O error");
}
