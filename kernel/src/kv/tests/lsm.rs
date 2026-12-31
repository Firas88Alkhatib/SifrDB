//! In-QEMU tests of the LSM engine in the service (`kv::lsm`, roadmap 7.3b-ii), in a WAL [`Session`] (every core's
//! range formatted, durability on) with a small freeze size so a few hundred KiB of writes freeze and flush several
//! stores per core: keys read back from memtables and tables, before and after a restart; every command on keys that
//! live only in tables; DBSIZE and KEYS exact over both; back-pressure parks writes and resumes them; a full table
//! area refuses writes with `-ERR disk full` while reads work; FLUSHALL removes the tables.

use alloc::{format, string::String, vec, vec::Vec};
use core::sync::atomic::Ordering;

use kvstore::mem::MAX_FROZEN;

use super::{
    MemPipe, YieldNow, bulk, cmd, keys_of, serve, setup,
    wal::{Client, Session, drive, drive_until, info, kick_here, pump, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    kv::{
        lsm::{self, COMPACT_HOLD, DROP_HOLD, FLUSH_HOLD, LsmInfo, TABLE_LIMIT},
        server::Shared,
        wal::{FAIL_NEXT, HOLD},
    },
    reactor::block_on,
    run_on,
    time::{self, Duration},
};

/// The freeze size of these tests: a few dozen 512-byte values.
pub(super) const SMALL: usize = 32 << 10;

fn freeze_at_here(bytes: usize) -> u64 {
    lsm::set_freeze_at(bytes);
    0
}

pub(super) fn freeze_now_here(_: usize) -> u64 {
    u64::from(lsm::freeze_now_here())
}

pub(super) fn kick_flusher_here(_: usize) -> u64 {
    lsm::kick_flusher_here();
    0
}

fn info_here(arg: usize) -> u64 {
    // SAFETY: `arg` is the caller's `Option<LsmInfo>`, which it reads only after `run_on` returned.
    let out = unsafe { &mut *(arg as *mut Option<LsmInfo>) };
    *out = lsm::inspect();
    1
}

/// Core `c`'s engine state.
pub(super) fn lsm_info(c: usize) -> LsmInfo {
    let mut out: Option<LsmInfo> = None;
    run_on(c, info_here, &mut out as *mut Option<LsmInfo> as usize).expect("run_on");
    out.unwrap_or_else(|| panic!("CPU {c} has no engine"))
}

/// Every core freezes at `bytes`.
pub(super) fn freeze_at_all(bytes: usize) {
    for c in 0..cpu_count() {
        run_on(c, freeze_at_here, bytes).expect("run_on");
    }
}

/// Reactor passes on this core until `ok(core c's state)` (20 s at most); that state.
pub(super) fn wait_for(c: usize, what: &str, ok: impl Fn(&LsmInfo) -> bool) -> LsmInfo {
    let deadline = time::now() + Duration::from_secs(20);
    loop {
        let i = lsm_info(c);
        if ok(&i) {
            return i;
        }
        assert!(time::now() < deadline, "CPU {c}: no {what} after 20 s: {i:?}");
        block_on(YieldNow(false));
    }
}

/// No compaction begins on any core until the session ends (tests of tables as flushes leave them).
pub(super) fn hold_compactions() {
    for hold in &COMPACT_HOLD[..cpu_count()] {
        hold.store(true, Ordering::SeqCst);
    }
}

/// Freezes every core's active store and waits until every frozen store is in a table.
pub(super) fn flush_all() {
    for c in 0..cpu_count() {
        run_on(c, freeze_now_here, 0).expect("run_on");
    }
    for c in 0..cpu_count() {
        wait_for(c, "flush", |i| i.frozen == 0);
    }
}

/// "Reboots" every core (log and tables recovered) at the small freeze size again.
fn restart_all() {
    for c in 0..cpu_count() {
        recover(c);
    }
    freeze_at_all(SMALL);
}

/// Sends `input` on a fresh connection and checks the replies are exactly `want`.
fn expect(input: &[u8], want: &[u8], what: &str) {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(1 << 16, usize::MAX);
    // Done at as many complete replies as wanted (a wrong, shorter reply fails at once instead of timing out).
    let n = replies(want).map_or(usize::MAX, |r| r.len());
    let got = serve(&mut conn, &mut sh, &mut pipe, input, |o| {
        o.len() >= want.len() || replies(o).is_some_and(|r| r.len() >= n)
    });
    assert!(
        got == want,
        "{what}: got {:?}, want {:?}",
        String::from_utf8_lossy(&got[..got.len().min(400)]),
        String::from_utf8_lossy(&want[..want.len().min(400)])
    );
}

/// The 512-byte value of key `k` in round `round`.
pub(super) fn value(k: &[u8], round: u8) -> Vec<u8> {
    let mut v = format!("{}#{round}:", String::from_utf8_lossy(k)).into_bytes();
    v.resize(512, b'a' + round % 26);
    v
}

/// SETs `keys` to their `round` values, `chunk` per connection.
fn set_all(keys: &[Vec<u8>], round: u8) {
    for chunk in keys.chunks(32) {
        let mut input = Vec::new();
        for k in chunk {
            input.extend(cmd(&[b"SET", k, &value(k, round)]));
        }
        expect(&input, &b"+OK\r\n".repeat(chunk.len()), "SET");
    }
}

/// GETs every key (pipelined in chunks) and checks it against `want`.
fn check_all(want: &[(Vec<u8>, Option<Vec<u8>>)], what: &str) {
    for chunk in want.chunks(32) {
        let mut input = Vec::new();
        let mut out = Vec::new();
        for (k, v) in chunk {
            input.extend(cmd(&[b"GET", k]));
            out.extend(v.as_ref().map_or(b"$-1\r\n".to_vec(), |v| bulk(v)));
        }
        expect(&input, &out, what);
    }
}

/// `KEYS pattern`'s keys, sorted.
fn keys(pattern: &[u8]) -> Vec<Vec<u8>> {
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(1 << 16, usize::MAX);
    let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"KEYS", pattern]), complete_array);
    let mut keys =
        parse_array(&out).unwrap_or_else(|| panic!("KEYS: not an array: {:?}", String::from_utf8_lossy(&out)));
    keys.sort();
    keys
}

/// A complete array of bulk strings (or an error).
fn complete_array(o: &[u8]) -> bool {
    o.starts_with(b"-") && o.ends_with(b"\r\n") || parse_array(o).is_some()
}

/// The bulk strings of a complete RESP array, `None` while incomplete.
pub(super) fn parse_array(o: &[u8]) -> Option<Vec<Vec<u8>>> {
    fn line(o: &[u8], at: usize) -> Option<(usize, usize)> {
        let eol = o[at..].windows(2).position(|w| w == b"\r\n")? + at;
        let n = core::str::from_utf8(&o[at + 1..eol]).ok()?.parse().ok()?;
        Some((n, eol + 2))
    }
    if o.first() != Some(&b'*') {
        return None;
    }
    let (n, mut at) = line(o, 0)?;
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        if o.get(at) != Some(&b'$') {
            return None;
        }
        let (len, start) = line(o, at)?;
        if o.len() < start + len + 2 {
            return None;
        }
        keys.push(o[start..start + len].to_vec());
        at = start + len + 2;
    }
    (at == o.len()).then_some(keys)
}

/// Keys of every core, `n` each, interleaved.
fn keys_all(n: usize, tag: &str) -> Vec<Vec<u8>> {
    let per: Vec<Vec<Vec<u8>>> = (0..cpu_count()).map(|c| keys_of(c, n, tag)).collect();
    (0..n).flat_map(|i| per.iter().map(move |k| k[i].clone())).collect()
}

fn int(n: i64) -> Vec<u8> {
    format!(":{n}\r\n").into_bytes()
}

/// Several memtables' worth per core: stores freeze and flush into tables while writes go on, and every key reads
/// back from memtables and tables, overwritten and deleted ones included; after a restart (log replayed from each
/// table's checkpoint) too; a read that misses memory reads its table from the disk.
#[test_case]
fn lsm_writes_flush_into_tables_and_read_back_before_and_after_restart() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let cores = cpu_count();
    let k = keys_all(200, "lsm-flush");
    set_all(&k, 0);
    // A third overwritten and a sixth deleted, after the first tables were written.
    set_all(&k[..k.len() / 3], 1);
    for chunk in k[k.len() / 2..k.len() / 2 + k.len() / 6].chunks(16) {
        let mut input = Vec::new();
        for key in chunk {
            input.extend(cmd(&[b"DEL", key]));
        }
        expect(&input, &int(1).repeat(chunk.len()), "DEL");
    }
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> = k
        .iter()
        .enumerate()
        .map(|(i, key)| {
            let v = if i < k.len() / 3 {
                Some(value(key, 1))
            } else if (k.len() / 2..k.len() / 2 + k.len() / 6).contains(&i) {
                None
            } else {
                Some(value(key, 0))
            };
            (key.clone(), v)
        })
        .collect();
    for c in 0..cores {
        let i = wait_for(c, "tables", |i| i.stats.flushes >= 2 && i.tables >= 1 && i.frozen == 0);
        assert!(i.stats.flushed_entries > 0 && i.stats.table_pages > 0, "CPU {c}: {i:?}");
        assert!(i.checkpoint.lsn > 0, "CPU {c}: {i:?}");
        assert!(!i.disk_full && !i.broken && !i.drop_tables, "CPU {c}: {i:?}");
    }
    check_all(&want, "before the restart");
    restart_all();
    let mut reads = 0;
    for c in 0..cores {
        let i = lsm_info(c);
        assert!(i.tables >= 1, "CPU {c}: tables lost in the restart: {i:?}");
        reads += i.stats.reads;
    }
    assert_eq!(reads, 0);
    check_all(&want, "after the restart");
    for c in 0..cores {
        let i = lsm_info(c);
        assert!(i.stats.reads > 0 && i.stats.blocks_read > 0, "CPU {c}: no read missed memory: {i:?}");
        assert_eq!((i.jobs, i.held), (0, 0), "CPU {c}: {i:?}");
    }
    // Everything flushed, then restarted again: memory holds nothing, every key comes from a table.
    flush_all();
    restart_all();
    check_all(&want, "from tables only");
    for c in 0..cores {
        let s = lsm_info(c).stats;
        assert!(s.reads >= (want.len() / cores / 2) as u64, "CPU {c}: {s:?}");
        info!(
            "lsm test: CPU {c}: {} table reads, mean {} us, max {} us, {} blocks",
            s.reads,
            s.read_ns / s.reads.max(1) / 1000,
            s.read_max_ns / 1000,
            s.blocks_read
        );
    }
}

/// Flush throughput (8 MiB of 1 KiB values per core at a 4 MiB freeze size; a quarter of that in debug builds, whose
/// figures say little) and recovery time (logged, not asserted).
#[test_case]
fn lsm_flush_throughput() {
    let _s = Session::start();
    let scale = if cfg!(debug_assertions) { 4 } else { 1 };
    freeze_at_all((4 << 20) / scale);
    let k = keys_all(8 * 1024 / scale, "lsm-rate");
    for chunk in k.chunks(64) {
        let mut input = Vec::new();
        for key in chunk {
            let mut v = value(key, 0);
            v.resize(1024, b'r');
            input.extend(cmd(&[b"SET", key, &v]));
        }
        expect(&input, &b"+OK\r\n".repeat(chunk.len()), "SET");
    }
    flush_all();
    for c in 0..cpu_count() {
        let s = lsm_info(c).stats;
        assert!(s.flushes >= 2, "CPU {c}: {s:?}");
        let mb_s = s.flushed_bytes as f64 / 1e6 / (s.flush_ns.max(1) as f64 / 1e9);
        info!(
            "lsm test: CPU {c}: {} flushes, {} entries, {} KiB in {} ms ({mb_s:.0} MB/s), slowest {} ms, {} pages",
            s.flushes,
            s.flushed_entries,
            s.flushed_bytes >> 10,
            s.flush_ns / 1_000_000,
            s.flush_max_ns / 1_000_000,
            s.table_pages
        );
    }
    // Recovery: 3 tables per core and a log tail of a quarter of the data per core (the second write of every key
    // in it, not flushed).
    let tail = &k[..k.len() / 4];
    set_all(tail, 1);
    for c in 0..cpu_count() {
        let t0 = time::now();
        let replayed = recover(c);
        let took = time::now().saturating_duration_since(t0);
        assert!(replayed >= (tail.len() / cpu_count() / 2) as u64, "CPU {c}: {replayed} records replayed");
        info!(
            "lsm test: CPU {c}: recovered {} tables and replayed {replayed} records in {} us",
            lsm_info(c).tables,
            took.as_micros()
        );
    }
    freeze_at_all(SMALL);
    check_all(&tail.iter().map(|key| (key.clone(), Some(value(key, 1)))).collect::<Vec<_>>(), "after recovery");
}

/// Every command on keys that live only in tables (local and remote owners): DEL counts them, EXISTS sees them,
/// INCR/APPEND/GETSET/STRLEN build on their values, SET NX/XX see them; the results survive a restart.
#[test_case]
fn lsm_commands_on_keys_only_in_tables() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let cores = cpu_count();
    let mut many = Vec::new();
    for c in [me, (me + 1) % cores] {
        let k = keys_of(c, 10, "lsm-only");
        let mut input = Vec::new();
        for (i, key) in k.iter().enumerate() {
            let v = if i == 2 { b"10".to_vec() } else { format!("v{i}").into_bytes() };
            input.extend(cmd(&[b"SET", key, &v]));
        }
        expect(&input, &b"+OK\r\n".repeat(k.len()), "SET");
        flush_all();
        let i = lsm_info(c);
        assert!(i.tables >= 1 && i.frozen == 0, "CPU {c}: {i:?}");
        let missing = keys_of(c, 11, "lsm-only").remove(10);
        let mut input = Vec::new();
        let mut want = Vec::new();
        input.extend(cmd(&[b"GET", &k[1]]));
        want.extend(bulk(b"v1"));
        input.extend(cmd(&[b"DEL", &k[0]]));
        want.extend(int(1));
        input.extend(cmd(&[b"DEL", &k[0]]));
        want.extend(int(0));
        input.extend(cmd(&[b"EXISTS", &k[1], &k[0], &k[1], &missing]));
        want.extend(int(2));
        input.extend(cmd(&[b"INCR", &k[2]]));
        want.extend(int(11));
        input.extend(cmd(&[b"APPEND", &k[3], b"xy"]));
        want.extend(int(4));
        input.extend(cmd(&[b"GETSET", &k[4], b"new"]));
        want.extend(bulk(b"v4"));
        input.extend(cmd(&[b"SET", &k[5], b"no", b"NX"]));
        want.extend_from_slice(b"$-1\r\n");
        input.extend(cmd(&[b"SET", &k[6], b"yes", b"XX"]));
        want.extend_from_slice(b"+OK\r\n");
        input.extend(cmd(&[b"SET", &missing, b"no", b"XX"]));
        want.extend_from_slice(b"$-1\r\n");
        input.extend(cmd(&[b"STRLEN", &k[7]]));
        want.extend(int(2));
        input.extend(cmd(&[b"DECRBY", &k[1], b"1"]));
        want.extend_from_slice(b"-ERR value is not an integer or out of range\r\n");
        expect(&input, &want, &format!("CPU {c}"));
        many.extend(k[8..].iter().cloned());
        let after: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
            (k[0].clone(), None),
            (k[1].clone(), Some(b"v1".to_vec())),
            (k[2].clone(), Some(b"11".to_vec())),
            (k[3].clone(), Some(b"v3xy".to_vec())),
            (k[4].clone(), Some(b"new".to_vec())),
            (k[5].clone(), Some(b"v5".to_vec())),
            (k[6].clone(), Some(b"yes".to_vec())),
            (missing.clone(), None),
        ];
        check_all(&after, "after the commands");
        restart_all();
        check_all(&after, "after the restart");
    }
    // One DEL and one EXISTS over table-only keys of two cores and a missing key.
    let mut del: Vec<&[u8]> = vec![b"EXISTS"];
    del.extend(many.iter().map(Vec::as_slice));
    del.push(b"lsm-only-missing");
    expect(&cmd(&del), &int(many.len() as i64), "multi-key EXISTS");
    del[0] = b"DEL";
    expect(&cmd(&del), &int(many.len() as i64), "multi-key DEL");
    expect(&cmd(&del), &int(0), "multi-key DEL again");
    restart_all();
    del[0] = b"EXISTS";
    expect(&cmd(&del), &int(0), "multi-key EXISTS after the restart");
}

/// DBSIZE and KEYS are exact over memtables and tables: a key in several tables counts once, a deleted one not at all.
#[test_case]
fn lsm_dbsize_and_keys_are_exact() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let k = keys_all(120, "lsm-scan");
    set_all(&k, 0);
    flush_all();
    // Overwrites (in a second table and in memory), deletes (tombstones over tables) and new keys.
    set_all(&k[..40], 1);
    flush_all();
    set_all(&k[20..60], 2);
    let mut input = Vec::new();
    for key in &k[60..80] {
        input.extend(cmd(&[b"DEL", key]));
    }
    expect(&input, &int(1).repeat(20), "DEL");
    let fresh = keys_all(10, "lsm-fresh");
    set_all(&fresh, 0);
    let mut want: Vec<Vec<u8>> = k[..60].iter().chain(&k[80..]).cloned().collect();
    want.sort();
    let n = want.len() + fresh.len();
    expect(&cmd(&[b"DBSIZE"]), &int(n as i64), "DBSIZE");
    assert_eq!(keys(b"lsm-scan:*"), want);
    let mut all = want.clone();
    all.extend(fresh.iter().cloned());
    all.sort();
    assert_eq!(keys(b"*"), all);
    let ones: Vec<Vec<u8>> = want.iter().filter(|k| k.starts_with(b"lsm-scan:1")).cloned().collect();
    assert_eq!(keys(b"lsm-scan:1*"), ones);
    assert_eq!(keys(b"nothing*"), Vec::<Vec<u8>>::new());
    restart_all();
    expect(&cmd(&[b"DBSIZE"]), &int(n as i64), "DBSIZE after the restart");
    assert_eq!(keys(b"*"), all);
    let mut scans = 0;
    for c in 0..cpu_count() {
        scans += lsm_info(c).stats.scans;
    }
    assert!(scans > 0, "no merge scan ran");
}

/// With the flusher held, a core with `MAX_FROZEN` frozen stores parks writes (no error, no reply) while reads keep
/// working; released, every parked write runs in order.
#[test_case]
fn lsm_back_pressure_parks_writes_and_resumes() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let mine = keys_of(me, 1, "lsm-park-mine").remove(0);
    expect(&cmd(&[b"SET", &mine, b"mine"]), b"+OK\r\n", "SET");
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 400, "lsm-park");
        expect(&cmd(&[b"SET", &k[0], b"first"]), b"+OK\r\n", "SET");
        FLUSH_HOLD[c].store(true, Ordering::SeqCst);
        let (mut conn, mut sh) = setup();
        let mut pipe = MemPipe::new(1 << 16, usize::MAX);
        let mut input = Vec::new();
        for key in &k[1..] {
            input.extend(cmd(&[b"SET", key, &value(key, 0)]));
        }
        // Feed what fits, until the core holds `MAX_FROZEN` stores and parks.
        let mut out = Vec::new();
        let mut fed = 0;
        let deadline = time::now() + Duration::from_secs(20);
        while lsm_info(c).stats.parked == 0 {
            assert!(time::now() < deadline, "CPU {c}: never parked: {:?}", lsm_info(c));
            fed += pipe.feed(&input[fed..]);
            out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 4));
        }
        out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 100));
        let i = lsm_info(c);
        assert_eq!((i.frozen, i.tables), (MAX_FROZEN, 0), "CPU {c}: {i:?}");
        let acked = out.len() / 5;
        assert_eq!(out, b"+OK\r\n".repeat(acked), "CPU {c}: a parked write got a reply");
        assert!(acked < k.len() - 1, "CPU {c}: every write was acknowledged while parked");
        // Reads answer meanwhile: on the parked core when it is this one (requests forwarded from one core run in
        // order, so a remote read queues behind the parked writes), on this core always.
        if c == me {
            expect(&cmd(&[b"GET", &k[0]]), &bulk(b"first"), "GET while parked");
        }
        expect(&cmd(&[b"GET", &mine]), &bulk(b"mine"), "GET on another core while parked");
        FLUSH_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        out.extend(serve(&mut conn, &mut sh, &mut pipe, &input[fed..], |o| o.len() >= 5 * (k.len() - 1) - out.len()));
        assert_eq!(out, b"+OK\r\n".repeat(k.len() - 1), "CPU {c}");
        let i = wait_for(c, "flushes", |i| i.frozen == 0);
        assert!(i.tables >= 1 && i.stats.flushes >= MAX_FROZEN as u64, "CPU {c}: {i:?}");
        assert_eq!(info(c).stats.full, 0, "CPU {c}: -ERR WAL full");
        let want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
            k[1..].iter().map(|key| (key.clone(), Some(value(key, 0)))).collect();
        check_all(&want, "after parking");
    }
}

/// A table area too small for the next table: writes that need a flush get `-ERR disk full` (nothing changed), the
/// acknowledged ones and reads keep working; once there is room again writes resume.
#[test_case]
fn lsm_a_full_table_area_refuses_writes_and_reads_still_work() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let full = b"-ERR disk full: no room to flush, write refused\r\n";
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 400, "lsm-full");
        TABLE_LIMIT[c].store(1, Ordering::SeqCst);
        let mut acked = Vec::new();
        let mut refused = 0;
        for key in &k {
            let (mut conn, mut sh) = setup();
            let mut pipe = MemPipe::new(1 << 16, usize::MAX);
            let out =
                serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", key, &value(key, 0)]), |o| o.ends_with(b"\r\n"));
            if out == b"+OK\r\n" {
                acked.push(key.clone());
            } else {
                assert_eq!(out, full, "CPU {c}");
                refused += 1;
            }
            if refused >= 3 {
                break;
            }
        }
        let i = lsm_info(c);
        assert!(refused >= 3 && i.disk_full && i.tables == 0 && i.stats.refused >= 3, "CPU {c}: {i:?}");
        let want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
            acked.iter().map(|key| (key.clone(), Some(value(key, 0)))).collect();
        check_all(&want, "with the table area full");
        let refused_key = &k[acked.len()];
        expect(&cmd(&[b"GET", refused_key]), b"$-1\r\n", "a refused write");
        TABLE_LIMIT[c].store(0, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        expect(&cmd(&[b"SET", refused_key, b"now"]), b"+OK\r\n", "SET after room");
        let i = wait_for(c, "flushes", |i| i.frozen == 0 && i.tables > 0);
        assert!(!i.disk_full, "CPU {c}: {i:?}");
        check_all(&want, "after the flushes");
        expect(&cmd(&[b"GET", refused_key]), &bulk(b"now"), "GET");
    }
}

/// FLUSHALL with tables on disk: every key is gone at once, the tables leave the manifest (also across a restart);
/// a store frozen before FLUSHALL whose flush was held is never committed.
#[test_case]
fn lsm_flushall_removes_the_tables() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let cores = cpu_count();
    let k = keys_all(100, "lsm-fa");
    set_all(&k, 0);
    flush_all();
    let generations: Vec<u64> = (0..cores).map(|c| lsm_info(c).generation).collect();
    for c in 0..cores {
        assert!(lsm_info(c).tables > 0, "CPU {c}");
    }
    // One core's frozen store waits for its flush across FLUSHALL.
    let me = get_cpu_id();
    let held = (me + 1) % cores;
    set_all(&keys_of(held, 20, "lsm-fa-held"), 0);
    FLUSH_HOLD[held].store(true, Ordering::SeqCst);
    assert_eq!(run_on(held, freeze_now_here, 0).expect("run_on"), 1);
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
    expect(&cmd(&[b"DBSIZE"]), &int(0), "DBSIZE");
    let gone: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().map(|key| (key.clone(), None)).collect();
    check_all(&gone, "after FLUSHALL");
    FLUSH_HOLD[held].store(false, Ordering::SeqCst);
    run_on(held, kick_flusher_here, 0).expect("run_on");
    for (c, &before) in generations.iter().enumerate() {
        let i = wait_for(c, "table removal", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables);
        assert!(i.stats.removals >= 1 && i.generation > before, "CPU {c}: {i:?}");
    }
    // Writes after FLUSHALL flush into new tables; a restart keeps only them.
    let after = keys_all(10, "lsm-fa-after");
    set_all(&after, 3);
    flush_all();
    restart_all();
    check_all(&gone, "after FLUSHALL and a restart");
    check_all(&keys_of(held, 20, "lsm-fa-held").into_iter().map(|k| (k, None)).collect::<Vec<_>>(), "held store");
    check_all(&after.iter().map(|k| (k.clone(), Some(value(k, 3)))).collect::<Vec<_>>(), "after FLUSHALL");
    expect(&cmd(&[b"DBSIZE"]), &int(after.len() as i64), "DBSIZE after the restart");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): tombstones over older tables, the per-key order of commands behind a table read, reads,
// DBSIZE and KEYS while a flush runs, FLUSHALL in the middle of a flush, a restart in the middle of a flush.

/// When a connection's output is complete.
type Done = dyn Fn(&[u8]) -> bool;

/// Sends `inputs` on one connection each, all fed before the first pass and polled in order within each pass (so the
/// first connection's commands reach the owner first), until `done[i](output i)` for every connection (20 s at most).
fn serve_many(inputs: &[&[u8]], done: &[&Done]) -> Vec<Vec<u8>> {
    let n = inputs.len();
    let mut conns: Vec<_> = (0..n).map(|_| setup()).collect();
    let mut pipes: Vec<MemPipe> = (0..n).map(|_| MemPipe::new(1 << 16, usize::MAX)).collect();
    let mut fed = vec![0usize; n];
    let mut outs = vec![Vec::new(); n];
    let deadline = time::now() + Duration::from_secs(20);
    block_on(async {
        loop {
            for i in 0..n {
                fed[i] += pipes[i].feed(&inputs[i][fed[i]..]);
            }
            for i in 0..n {
                let (conn, sh) = &mut conns[i];
                conn.poll(&mut pipes[i], sh);
                sh.flush_releases();
                outs[i].append(&mut pipes[i].tx);
            }
            if (0..n).all(|i| fed[i] == inputs[i].len() && done[i](&outs[i])) {
                return;
            }
            assert!(
                time::now() < deadline,
                "no complete replies after 20 s: {:?}",
                outs.iter().map(|o| String::from_utf8_lossy(&o[..o.len().min(200)])).collect::<Vec<_>>()
            );
            YieldNow(false).await;
        }
    });
    outs
}

/// The raw replies of `o` (simple, error, integer, bulk or nil), `None` while one is incomplete.
fn replies(o: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut at = 0;
    let mut out = Vec::new();
    while at < o.len() {
        let eol = o[at..].windows(2).position(|w| w == b"\r\n")? + at;
        let mut end = eol + 2;
        if o[at] == b'$' && !o[at..].starts_with(b"$-1") {
            let len: usize = core::str::from_utf8(&o[at + 1..eol]).ok()?.parse().ok()?;
            end = eol + 2 + len + 2;
            if o.len() < end {
                return None;
            }
        }
        out.push(o[at..end].to_vec());
        at = end;
    }
    Some(out)
}

/// `done` for `serve_many`: `n` complete replies.
fn n_replies(n: usize) -> impl Fn(&[u8]) -> bool {
    move |o| replies(o).is_some_and(|r| r.len() >= n)
}

/// A key deleted in a newer table and set in an older one is gone: every command sees no key (not the older table's
/// value), local and remote owners, and their results (APPEND and INCR starting from nothing, APPEND chains on a base
/// that lives only in a table) are rebuilt the same by the replay after a restart (`lsm::Resolver`).
#[test_case]
fn lsm_tombstones_in_tables_shadow_older_tables_through_commands_and_replay() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    // The tombstones stay in a table of their own over the older one.
    hold_compactions();
    let me = get_cpu_id();
    let cores = cpu_count();
    for c in [me, (me + 1) % cores] {
        let k = keys_of(c, 10, "lsm-tomb");
        let mut input = Vec::new();
        for (i, key) in k.iter().enumerate() {
            input.extend(cmd(&[b"SET", key, if i == 2 { b"41" } else { b"old" }]));
        }
        expect(&input, &b"+OK\r\n".repeat(k.len()), "SET");
        flush_all();
        // k[0..8] deleted into a second table; k[8], k[9] stay in the first.
        let mut input = Vec::new();
        for key in &k[..8] {
            input.extend(cmd(&[b"DEL", key]));
        }
        expect(&input, &int(1).repeat(8), "DEL");
        flush_all();
        restart_all();
        let i = lsm_info(c);
        assert!(i.tables >= 2 && i.frozen == 0, "CPU {c}: {i:?}");
        let mut input = Vec::new();
        let mut want = Vec::new();
        for (args, reply) in [
            (vec![&b"GET"[..], &k[0]], b"$-1\r\n".to_vec()),
            (vec![b"EXISTS", &k[0], &k[1], &k[8]], int(1)),
            (vec![b"DEL", &k[1]], int(0)),
            (vec![b"INCR", &k[2]], int(1)),
            (vec![b"APPEND", &k[3], b"x"], int(1)),
            (vec![b"SET", &k[4], b"nx", b"NX"], b"+OK\r\n".to_vec()),
            (vec![b"SET", &k[5], b"xx", b"XX"], b"$-1\r\n".to_vec()),
            (vec![b"GETSET", &k[6], b"gs"], b"$-1\r\n".to_vec()),
            (vec![b"STRLEN", &k[7]], int(0)),
            // A base only in the older table, appended twice (both records relative to it in the log).
            (vec![b"APPEND", &k[8], b"+1"], int(5)),
            (vec![b"APPEND", &k[8], b"+2"], int(7)),
            (vec![b"INCRBY", &k[9], b"1"], b"-ERR value is not an integer or out of range\r\n".to_vec()),
        ] {
            input.extend(cmd(&args));
            want.extend(reply);
        }
        expect(&input, &want, &format!("CPU {c}: commands over tombstones"));
        let after: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
            (k[0].clone(), None),
            (k[1].clone(), None),
            (k[2].clone(), Some(b"1".to_vec())),
            (k[3].clone(), Some(b"x".to_vec())),
            (k[4].clone(), Some(b"nx".to_vec())),
            (k[5].clone(), None),
            (k[6].clone(), Some(b"gs".to_vec())),
            (k[7].clone(), None),
            (k[8].clone(), Some(b"old+1+2".to_vec())),
            (k[9].clone(), Some(b"old".to_vec())),
        ];
        check_all(&after, "after the commands");
        // Replayed from the log over the two tables (nothing flushed since the commands).
        restart_all();
        assert!(lsm_info(c).tables >= 2, "CPU {c}");
        check_all(&after, "after the replay");
        let mut scan: Vec<Vec<u8>> = after.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k.clone()).collect();
        scan.sort();
        let got: Vec<Vec<u8>> = keys(b"lsm-tomb:*").into_iter().filter(|key| k.contains(key)).collect();
        assert_eq!(got, scan, "CPU {c}: KEYS over tombstones");
    }
}

/// Commands on a key whose table read is in flight wait for it, in arrival order, from two connections, for a local
/// owner and through the mesh: the second APPEND builds on the first (no lost update), each connection's replies
/// keep its order, and the last value has both.
#[test_case]
fn lsm_commands_behind_a_table_read_keep_their_order() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let cores = cpu_count();
    for c in [me, (me + 1) % cores] {
        let k = keys_of(c, 4, "lsm-order");
        let mut input = Vec::new();
        for key in &k {
            input.extend(cmd(&[b"SET", key, b"base"]));
        }
        expect(&input, &b"+OK\r\n".repeat(k.len()), "SET");
        flush_all();
        let waited = lsm_info(c).stats.waited;
        // Two connections race on k[0] (both APPENDs need its base from the table); one also on k[1] after a GET.
        let a = [cmd(&[b"APPEND", &k[0], b"-a"]), cmd(&[b"GET", &k[0]]), cmd(&[b"GET", &k[1]])].concat();
        let b = [
            cmd(&[b"APPEND", &k[0], b"-b"]),
            cmd(&[b"GET", &k[0]]),
            cmd(&[b"SET", &k[1], b"new"]),
            cmd(&[b"GET", &k[1]]),
        ]
        .concat();
        let outs = serve_many(&[&a, &b], &[&n_replies(3), &n_replies(4)]);
        let (ra, rb) = (replies(&outs[0]).expect("a"), replies(&outs[1]).expect("b"));
        let s = |r: &[Vec<u8>]| r.iter().map(|x| String::from_utf8_lossy(x).into_owned()).collect::<Vec<_>>();
        let what = format!("CPU {c}: a {:?}, b {:?}", s(&ra), s(&rb));
        assert_eq!(ra[0], int(6), "{what}: the first APPEND");
        assert_eq!(rb[0], int(8), "{what}: the second APPEND lost the first");
        assert!(ra[1] == bulk(b"base-a") || ra[1] == bulk(b"base-a-b"), "{what}");
        assert_eq!(rb[1], bulk(b"base-a-b"), "{what}");
        assert!(ra[2] == bulk(b"base") || ra[2] == bulk(b"new"), "{what}");
        assert_eq!(rb[2..], [b"+OK\r\n".to_vec(), bulk(b"new")], "{what}");
        assert!(lsm_info(c).stats.waited > waited, "CPU {c}: no command waited behind a read: {what}");
        // One connection, pipelined over a key only in a table: replies in order, each seeing the one before.
        let p = [
            cmd(&[b"GET", &k[2]]),
            cmd(&[b"SET", &k[2], b"two"]),
            cmd(&[b"GET", &k[2]]),
            cmd(&[b"DEL", &k[2], &k[3]]),
            cmd(&[b"GET", &k[2]]),
            cmd(&[b"EXISTS", &k[3]]),
        ]
        .concat();
        let mut want = bulk(b"base");
        want.extend_from_slice(b"+OK\r\n");
        want.extend(bulk(b"two"));
        want.extend(int(2));
        want.extend_from_slice(b"$-1\r\n");
        want.extend(int(0));
        expect(&p, &want, &format!("CPU {c}: one pipelined connection"));
        check_all(&[(k[0].clone(), Some(b"base-a-b".to_vec())), (k[1].clone(), Some(b"new".to_vec()))], "final");
        let i = lsm_info(c);
        assert_eq!((i.jobs, i.held), (0, 0), "CPU {c}: {i:?}");
    }
}

/// Reads, DBSIZE and KEYS while frozen stores are being flushed (and overwrites and deletes meanwhile) answer exactly
/// what was acknowledged, before, during and after each commit.
#[test_case]
fn lsm_reads_dbsize_and_keys_during_flushes_are_exact() {
    let _s = Session::start();
    // Big enough that a flush spans many reactor passes.
    freeze_at_all(1 << 20);
    let me = get_cpu_id();
    let cores = cpu_count();
    let mut model: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    let mut during = 0;
    for c in [me, (me + 1) % cores] {
        let k = keys_of(c, 1200, "lsm-during");
        set_all(&k, 0);
        let base = model.len();
        model.extend(k.iter().map(|key| (key.clone(), Some(value(key, 0)))));
        FLUSH_HOLD[c].store(true, Ordering::SeqCst);
        assert_eq!(run_on(c, freeze_now_here, 0).expect("run_on"), 1);
        FLUSH_HOLD[c].store(false, Ordering::SeqCst);
        run_on(c, kick_flusher_here, 0).expect("run_on");
        let mut round = 0usize;
        loop {
            let before = lsm_info(c);
            // An overwrite and a delete per round, on keys of the store being flushed.
            let (o, d) = (base + (round * 7) % 1200, base + (round * 13 + 5) % 1200);
            let mut input = cmd(&[b"SET", &model[o].0, &value(&model[o].0, 1)]);
            input.extend(cmd(&[b"DEL", &model[d].0]));
            let had = model[d].1.is_some() || o == d;
            expect(&input, &[b"+OK\r\n".to_vec(), int(i64::from(had))].concat(), "SET and DEL");
            model[o].1 = Some(value(&model[o].0, 1));
            model[d].1 = None;
            let live = model.iter().filter(|(_, v)| v.is_some()).count();
            expect(&cmd(&[b"DBSIZE"]), &int(live as i64), &format!("CPU {c}: DBSIZE in round {round}"));
            let sample: Vec<(Vec<u8>, Option<Vec<u8>>)> =
                (0..32).map(|j| model[base + (round * 37 + j * 31) % 1200].clone()).collect();
            check_all(&sample, &format!("CPU {c}: GET in round {round}"));
            if before.frozen > 0 {
                during += 1;
            }
            round += 1;
            if before.frozen == 0 && !before.flushing {
                break;
            }
            assert!(round < 10_000, "CPU {c}: the flush never ended: {before:?}");
        }
        let mut want: Vec<Vec<u8>> = model.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k.clone()).collect();
        want.sort();
        assert_eq!(keys(b"lsm-during:*"), want, "CPU {c}: KEYS after the flush");
        check_all(&model, "after the flush");
    }
    info!("lsm test: {during} rounds of reads, DBSIZE and writes began with a store frozen");
    assert!(during >= 1, "no round ran while a store was frozen");
    restart_all();
    check_all(&model, "after a restart");
}

/// FLUSHALL while a flush is in progress (begun, not committed): every key is gone, the flush is abandoned (or its
/// table removed with the others), nothing of it comes back after a restart, and later writes flush normally.
#[test_case]
fn lsm_flushall_in_the_middle_of_a_flush() {
    let _s = Session::start();
    freeze_at_all(4 << 20);
    let me = get_cpu_id();
    let old = keys_all(100, "lsm-mid-old");
    set_all(&old, 0);
    flush_all();
    let k = keys_of(me, 3000, "lsm-mid");
    set_all(&k, 0);
    let dropped = lsm_info(me).stats.flushes_dropped;
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    // Passes of this core until its flusher has begun the flush (`begin_flush`), then FLUSHALL in the same step.
    let deadline = time::now() + Duration::from_secs(20);
    while !lsm_info(me).flushing {
        assert!(time::now() < deadline, "the flush never began: {:?}", lsm_info(me));
        block_on(YieldNow(false));
    }
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
    expect(&cmd(&[b"DBSIZE"]), &int(0), "DBSIZE right after FLUSHALL");
    for c in 0..cpu_count() {
        let i = wait_for(c, "FLUSHALL done", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables && !i.flushing);
        assert!(!i.broken && !i.disk_full, "CPU {c}: {i:?}");
    }
    let i = lsm_info(me);
    assert!(i.stats.flushes_dropped > dropped, "the flush in progress was not abandoned: {i:?}");
    let gone: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().chain(&old).map(|key| (key.clone(), None)).collect();
    check_all(&gone, "after FLUSHALL");
    let after = keys_all(20, "lsm-mid-after");
    set_all(&after, 2);
    flush_all();
    restart_all();
    check_all(&gone, "after FLUSHALL and a restart");
    check_all(&after.iter().map(|key| (key.clone(), Some(value(key, 2)))).collect::<Vec<_>>(), "new writes");
    expect(&cmd(&[b"DBSIZE"]), &int(after.len() as i64), "DBSIZE after the restart");
}

/// A restart while a flush is in progress (its table pages partly written, no manifest commit) loses no acknowledged
/// write: recovery replays the log from the old checkpoint; the half-written pages are reused by later flushes.
/// Restarts at several points of the flush, local and remote cores; at least one lands before the commit.
#[test_case]
fn lsm_restart_in_the_middle_of_a_flush_loses_nothing() {
    let _s = Session::start();
    let me = get_cpu_id();
    let cores = cpu_count();
    let mut model: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    let (mut abandoned, mut committed) = (0, 0);
    for (round, passes) in [0usize, 0, 3, 20].into_iter().enumerate() {
        freeze_at_all(4 << 20);
        let c = if round % 2 == 0 { me } else { (me + 1) % cores };
        let k = keys_of(c, 2000, &format!("lsm-crash{round}"));
        set_all(&k, round as u8);
        model.extend(k.iter().map(|key| (key.clone(), Some(value(key, round as u8)))));
        let tables = lsm_info(c).tables;
        assert_eq!(run_on(c, freeze_now_here, 0).expect("run_on"), 1);
        let deadline = time::now() + Duration::from_secs(20);
        while !lsm_info(c).flushing {
            assert!(time::now() < deadline, "CPU {c}: the flush never began: {:?}", lsm_info(c));
            block_on(YieldNow(false));
        }
        for _ in 0..passes {
            block_on(YieldNow(false));
        }
        restart_all();
        let now = lsm_info(c).tables;
        if now == tables {
            abandoned += 1;
        } else {
            assert_eq!(now, tables + 1, "CPU {c}");
            committed += 1;
        }
        check_all(&model, &format!("round {round}: after a restart in a flush"));
    }
    info!("lsm test: restarts in a flush: {abandoned} before its commit, {committed} after");
    assert!(abandoned >= 1, "no restart landed before a flush's commit");
    // Everything flushed over the half-written pages, then read back from the tables alone.
    flush_all();
    restart_all();
    check_all(&model, "from tables after the restarts");
}

fn wal_kick_here(_: usize) -> u64 {
    crate::kv::wal::kick_here();
    0
}

/// A flush waits until its store's last record is durable in the log before its table can replace the log there
/// (the checkpoint released to must be behind the durable position): with the committer held, a frozen store whose
/// last write is not durable stays frozen; released, the write is acknowledged and the store flushed.
#[test_case]
fn lsm_a_flush_waits_until_its_records_are_durable() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 2, "lsm-durable");
    expect(&cmd(&[b"SET", &k[0], b"zero"]), b"+OK\r\n", "SET");
    crate::kv::wal::HOLD[me].store(true, Ordering::SeqCst);
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(1 << 16, usize::MAX);
    let set = cmd(&[b"SET", &k[1], b"one"]);
    let out = pump(&mut conn, &mut sh, &mut pipe, &set, 20);
    assert!(out.is_empty(), "acknowledged with the committer held: {:?}", String::from_utf8_lossy(&out));
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    // 300 ms of passes: a flush of this store takes a few ms (the time only gives a wrong flusher its chance; a right
    // one waits however long this is).
    let until = time::now() + Duration::from_millis(300);
    while time::now() < until {
        block_on(YieldNow(false));
    }
    let i = lsm_info(me);
    assert_eq!((i.tables, i.frozen, i.stats.flushes), (0, 1, 0), "flushed before its records were durable: {i:?}");
    crate::kv::wal::HOLD[me].store(false, Ordering::SeqCst);
    run_on(me, wal_kick_here, 0).expect("run_on");
    let out = serve(&mut conn, &mut sh, &mut pipe, b"", |o| o.len() >= 5);
    assert_eq!(out, b"+OK\r\n");
    let i = wait_for(me, "flush", |i| i.frozen == 0 && i.tables >= 1);
    assert!(!i.broken, "{i:?}");
    restart_all();
    check_all(&[(k[0].clone(), Some(b"zero".to_vec())), (k[1].clone(), Some(b"one".to_vec()))], "after a restart");
}

/// The heap bytes the cores other than this one hold (the test's own buffers and leaked pipes live on this core).
fn ap_live_bytes() -> u64 {
    let me = get_cpu_id();
    (0..cpu_count()).filter(|&c| c != me).fold(0u64, |s, c| s.wrapping_add(crate::memory::heap_live_bytes(c)))
}

/// The engine gives its memory back: after flushes, table reads, scans, waits behind reads, FLUSHALL and a restart,
/// the other cores hold what they held after the first restart (frozen stores, jobs, read buffers, flush pages,
/// KEYS parts and the per-core engine state all freed; the engine cell itself is allocated once, before the base).
#[test_case]
fn lsm_gives_its_memory_back() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let cores = cpu_count();
    let workload = |tag: &str| {
        let k = keys_all(60, tag);
        set_all(&k, 0);
        flush_all();
        set_all(&k[..20], 1);
        let held = ap_live_bytes();
        restart_all();
        check_all(&k[20..].iter().map(|key| (key.clone(), Some(value(key, 0)))).collect::<Vec<_>>(), "reads");
        expect(&cmd(&[b"DBSIZE"]), &int(k.len() as i64), "DBSIZE");
        assert_eq!(keys(format!("{tag}:*").as_bytes()).len(), k.len());
        let r = keys_of((me + 1) % cores, 1, tag).remove(0);
        let a = [cmd(&[b"APPEND", &r, b"-a"])].concat();
        let b = [cmd(&[b"APPEND", &r, b"-b"])].concat();
        serve_many(&[&a, &b], &[&n_replies(1), &n_replies(1)]);
        expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
        for c in 0..cores {
            wait_for(c, "FLUSHALL done", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables);
        }
        restart_all();
        held
    };
    workload("lsm-mem-warm");
    let base = ap_live_bytes();
    let held = workload("lsm-mem");
    let after = ap_live_bytes();
    // The measure sees the stores: the overwritten values (5 per core) were in memory at that point.
    let stored = held.wrapping_sub(base) as i64;
    assert!(stored >= (cores as i64 - 1) * 5 * 512, "the other cores' heaps grew by only {stored} bytes with data");
    let grew = after.wrapping_sub(base) as i64;
    info!("lsm test: the other cores' heaps changed by {grew} bytes over the workload");
    assert!(grew.unsigned_abs() < 16 << 10, "the other cores' heaps changed by {grew} bytes");
}

// ---------------------------------------------------------------------------------------------------------------------
// Fix round: retries woken by freed resources, a parked multi-key write keeps its order, read latency at QD1,
// FLUSHALL during a flush's commit I/O.

pub(super) fn wake_readers(c: usize) {
    fn on(_: usize) -> u64 {
        lsm::wake_readers_here();
        0
    }
    run_on(c, on, 0).expect("run_on");
}

/// More remote table reads than jobs on one core, with no write anywhere (no log batch, no flush to wake a retry):
/// with its readers held the core runs out of jobs and refuses the rest (`Busy`, queued as stalled requests); once
/// the readers go on, freed jobs wake the retries and every GET is answered with its value.
#[test_case]
fn lsm_more_remote_misses_than_jobs_are_all_answered() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let c = (get_cpu_id() + 1) % cpu_count();
    let k = keys_of(c, 128, "lsm-jobs");
    set_all(&k, 0);
    flush_all();
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    let inputs: Vec<Vec<u8>> = k.chunks(16).map(|ch| ch.iter().flat_map(|key| cmd(&[b"GET", key])).collect()).collect();
    let wants: Vec<Vec<u8>> = k.chunks(16).map(|ch| ch.iter().flat_map(|key| bulk(&value(key, 0))).collect()).collect();
    let mut conns: Vec<_> = (0..inputs.len()).map(|_| setup()).collect();
    let mut pipes: Vec<MemPipe> = (0..inputs.len()).map(|_| MemPipe::new(1 << 16, usize::MAX)).collect();
    let mut outs = vec![Vec::new(); inputs.len()];
    let stalled = info(c).stats.stalled;
    let deadline = time::now() + Duration::from_secs(20);
    for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
        outs[i].extend(pump(conn, sh, pipe, &inputs[i], 2));
    }
    // Until every job is taken and requests were refused for want of one.
    loop {
        if lsm_info(c).jobs == crate::kv::jobs::MAX_JOBS && info(c).stats.stalled > stalled {
            break;
        }
        assert!(time::now() < deadline, "the jobs never ran out: {:?} {:?}", lsm_info(c), info(c));
        for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
            outs[i].extend(pump(conn, sh, pipe, b"", 2));
        }
    }
    assert!(outs.iter().all(Vec::is_empty), "a GET was answered with the readers held");
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
        let want = &wants[i];
        let got = [outs[i].clone(), serve(conn, sh, pipe, b"", |o| o.len() + outs[i].len() >= want.len())].concat();
        assert!(&got == want, "connection {i}: {:?}", String::from_utf8_lossy(&got[..got.len().min(200)]));
    }
    let i = wait_for(c, "jobs freed", |i| i.jobs == 0 && i.held == 0);
    assert!(i.stats.reads >= k.len() as u64, "{i:?}");
}

/// More concurrent DBSIZE scans than scan slots on one core, with no write anywhere: with its readers held, the
/// core's slots fill and the rest wait; released, every DBSIZE answers the exact count.
#[test_case]
fn lsm_more_scans_than_slots_are_all_answered() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let c = (get_cpu_id() + 1) % cpu_count();
    let k = keys_all(40, "lsm-slots");
    set_all(&k, 0);
    flush_all();
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    let n = 10;
    let mut conns: Vec<_> = (0..n).map(|_| setup()).collect();
    let mut pipes: Vec<MemPipe> = (0..n).map(|_| MemPipe::new(4096, usize::MAX)).collect();
    let mut outs = vec![Vec::new(); n];
    for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
        outs[i].extend(pump(conn, sh, pipe, &cmd(&[b"DBSIZE"]), 2));
    }
    let deadline = time::now() + Duration::from_secs(20);
    // The slots are full once this many jobs wait for a reader (one scan per slot).
    while lsm_info(c).jobs < 4 {
        assert!(time::now() < deadline, "the scan slots never filled: {:?}", lsm_info(c));
        for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
            outs[i].extend(pump(conn, sh, pipe, b"", 2));
        }
    }
    for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
        outs[i].extend(pump(conn, sh, pipe, b"", 20));
    }
    assert!(outs.iter().all(Vec::is_empty), "a DBSIZE was answered with the readers held");
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    let want = int(k.len() as i64);
    for (i, ((conn, sh), pipe)) in conns.iter_mut().zip(&mut pipes).enumerate() {
        let got = serve(conn, sh, pipe, b"", |o| o.ends_with(b"\r\n"));
        assert_eq!(got, want, "connection {i}");
    }
    let i = wait_for(c, "jobs freed", |i| i.jobs == 0);
    assert!(i.stats.scans >= n as u64, "{i:?}");
}

/// A remote job's answer that finds the ring back to its requester full is kept and sent again once the ring has
/// room, with no write anywhere to wake it.
#[test_case]
fn lsm_a_remote_answer_to_a_full_ring_is_retried() {
    assert_eq!(get_cpu_id(), 0, "the boot CPU drains the ring only inside block_on");
    let _s = Session::start();
    freeze_at_all(SMALL);
    let c = 1;
    let key = keys_of(c, 1, "lsm-ring").remove(0);
    set_all(core::slice::from_ref(&key), 0);
    flush_all();
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let mut out = pump(&mut conn, &mut sh, &mut pipe, &cmd(&[b"GET", &key]), 20);
    let deadline = time::now() + Duration::from_secs(10);
    while lsm_info(c).jobs == 0 {
        assert!(time::now() < deadline, "the GET never became a job: {:?}", lsm_info(c));
        out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 5));
    }
    assert!(out.is_empty(), "answered with the readers held: {out:?}");
    // The boot CPU polls its mesh only inside `block_on`: from here until `serve` the ring stays full.
    assert!(super::wal::fill_ring_to_bsp(c) > 0, "the ring was full already");
    let retries = lsm_info(c).stats.answer_retries;
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    let deadline = time::now() + Duration::from_secs(10);
    while lsm_info(c).stats.answer_retries == retries {
        assert!(time::now() < deadline, "no answer was refused: {:?}", lsm_info(c));
    }
    let i = lsm_info(c);
    assert_eq!((i.held, i.jobs), (1, 1), "the refused answer keeps its job: {i:?}");
    assert_eq!(serve(&mut conn, &mut sh, &mut pipe, b"", |o| o.len() >= 7), bulk(&value(&key, 0)));
    let i = wait_for(c, "the answer out", |i| i.held == 0 && i.jobs == 0);
    assert!(i.stats.answer_retries > retries, "{i:?}");
}

/// A multi-key DEL whose local part is parked (the flusher held, `MAX_FROZEN` stores waiting) and a SET of one of
/// its keys that arrives after it: the SET waits in the sequencer behind the DEL (the parked part holds its keys)
/// instead of waiting for room of its own, so it runs after the DEL and the key exists at the end. On the DEL's own
/// connection nothing is parsed until a fan-out is answered (`server`), so the SET comes on a second connection;
/// the first pipelines one too, which must also come after.
#[test_case]
fn lsm_a_parked_multi_key_write_is_not_overtaken() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let a = keys_of(me, 1, "lsm-order-a").remove(0);
    let b = keys_of((me + 1) % cpu_count(), 1, "lsm-order-b").remove(0);
    expect(&[cmd(&[b"SET", &a, b"1"]), cmd(&[b"SET", &b, b"1"])].concat(), b"+OK\r\n+OK\r\n", "SET");
    FLUSH_HOLD[me].store(true, Ordering::SeqCst);
    // Fill this core until it parks writes.
    let fill = keys_of(me, 400, "lsm-order-fill");
    let input: Vec<u8> = fill.iter().flat_map(|key| cmd(&[b"SET", key, &value(key, 0)])).collect();
    let (mut fconn, mut fsh) = setup();
    let mut fpipe = MemPipe::new(1 << 16, usize::MAX);
    let mut fed = 0;
    let mut fout = Vec::new();
    let deadline = time::now() + Duration::from_secs(20);
    while lsm_info(me).stats.parked == 0 || lsm_info(me).frozen < MAX_FROZEN {
        assert!(time::now() < deadline, "never parked: {:?}", lsm_info(me));
        fed += fpipe.feed(&input[fed..]);
        fout.extend(pump(&mut fconn, &mut fsh, &mut fpipe, b"", 4));
    }
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let mut out =
        pump(&mut conn, &mut sh, &mut pipe, &[cmd(&[b"DEL", &a, &b]), cmd(&[b"APPEND", &a, b"y"])].concat(), 50);
    assert!(out.is_empty(), "answered while parked: {:?}", String::from_utf8_lossy(&out));
    let waited = lsm_info(me).stats.waited;
    let (mut conn2, mut sh2) = setup();
    let mut pipe2 = MemPipe::new(4096, usize::MAX);
    let mut out2 = pump(&mut conn2, &mut sh2, &mut pipe2, &cmd(&[b"SET", &a, b"x"]), 50);
    assert!(out2.is_empty(), "the SET was answered while the DEL was parked: {:?}", String::from_utf8_lossy(&out2));
    let i = lsm_info(me);
    assert!(i.stats.waited > waited, "the SET did not queue behind the parked DEL: {i:?}");
    FLUSH_HOLD[me].store(false, Ordering::SeqCst);
    run_on(me, kick_flusher_here, 0).expect("run_on");
    // The SET waits for the DEL's release, which its walk sends once its part on the other core is applied: both
    // connections are polled (as the server polls every connection).
    let deadline = time::now() + Duration::from_secs(20);
    while out.len() < 8 || out2.len() < 5 {
        assert!(
            time::now() < deadline,
            "no replies: {:?} {:?}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&out2)
        );
        out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 2));
        out2.extend(pump(&mut conn2, &mut sh2, &mut pipe2, b"", 2));
    }
    assert_eq!(out2, b"+OK\r\n");
    // DEL ran first (2 keys), the SET second, the APPEND (parsed once the DEL was answered) last.
    assert_eq!(out, b":2\r\n:2\r\n");
    fout.extend(serve(&mut fconn, &mut fsh, &mut fpipe, &input[fed..], |o| o.len() + fout.len() >= 5 * fill.len()));
    assert_eq!(fout, b"+OK\r\n".repeat(fill.len()));
    check_all(&[(a.clone(), Some(b"xy".to_vec())), (b.clone(), None)], "after the parked DEL");
    restart_all();
    check_all(&[(a, Some(b"xy".to_vec())), (b, None)], "after a restart");
}

/// Read latency at queue depth 1: one GET at a time on keys only in tables of this core (logged; mean per table
/// read and blocks per read).
#[test_case]
fn lsm_read_latency_at_queue_depth_one() {
    let _s = Session::start();
    freeze_at_all(4 << 20);
    let me = get_cpu_id();
    let k = keys_of(me, 2000, "lsm-qd1");
    set_all(&k, 0);
    flush_all();
    let before = lsm_info(me).stats;
    for key in k.iter().step_by(20) {
        expect(&cmd(&[b"GET", key]), &bulk(&value(key, 0)), "GET");
    }
    let s = lsm_info(me).stats;
    let reads = s.reads - before.reads;
    let blocks = s.blocks_read - before.blocks_read;
    assert_eq!(reads, 100, "{s:?}");
    info!(
        "lsm test: QD1: {reads} reads, mean {} us per block read, {:.2} blocks per read, max {} us",
        (s.read_ns - before.read_ns) / blocks.max(1) / 1000,
        blocks as f64 / reads as f64,
        s.read_max_ns / 1000
    );
}

/// FLUSHALL while a flush waits before its commit I/O (its table built): the table is committed, then removed with
/// the others; every key is gone, also after a restart.
#[test_case]
fn lsm_flushall_during_a_flush_commit() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 40, "lsm-commit");
    set_all(&k, 0);
    lsm::COMMIT_HOLD[me].store(true, Ordering::SeqCst);
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    let deadline = time::now() + Duration::from_secs(20);
    while !lsm::COMMIT_WAITING[me].load(Ordering::SeqCst) {
        assert!(time::now() < deadline, "the flush never reached its commit: {:?}", lsm_info(me));
        block_on(YieldNow(false));
    }
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
    lsm::COMMIT_HOLD[me].store(false, Ordering::SeqCst);
    let i = wait_for(me, "FLUSHALL done", |i| i.tables == 0 && i.frozen == 0 && !i.drop_tables && !i.flushing);
    assert!(!i.broken && !i.disk_full, "{i:?}");
    let gone: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().map(|key| (key.clone(), None)).collect();
    check_all(&gone, "after FLUSHALL");
    restart_all();
    check_all(&gone, "after a restart");
    expect(&cmd(&[b"DBSIZE"]), &int(0), "DBSIZE");
}

/// The tables a FLUSHALL drops stay until its log record is durable, for a local and a remote core: a log that fails
/// before that (the client gets the error) keeps them, and a restart brings everything back, an APPEND whose base is
/// only in a table included. A FLUSHALL whose record becomes durable removes them.
#[test_case]
fn lsm_flushall_keeps_the_tables_until_its_record_is_durable() {
    let _s = Session::start();
    hold_compactions();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    for c in [me, (me + 1) % cpu_count()] {
        let k = keys_of(c, 40, "lsm-fa-durable");
        set_all(&k, 0);
        flush_all();
        expect(&cmd(&[b"APPEND", &k[0], b"tail"]), &int(516), "APPEND");
        let mut want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
            k.iter().map(|key| (key.clone(), Some(value(key, 0)))).collect();
        want[0].1.as_mut().expect("a value").extend(b"tail");
        let gone: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().map(|key| (key.clone(), None)).collect();
        let before = lsm_info(c);
        assert!(before.tables > 0, "CPU {c}: {before:?}");
        for fails in [true, false] {
            HOLD[c].store(true, Ordering::SeqCst);
            let (mut conn, mut sh) = setup();
            let mut pipe = MemPipe::new(4096, usize::MAX);
            let mut out = pump(&mut conn, &mut sh, &mut pipe, &cmd(&[b"FLUSHALL"]), 2);
            let deadline = time::now() + Duration::from_secs(20);
            while info(c).pending_records == 0 {
                assert!(time::now() < deadline, "CPU {c}: FLUSHALL never ran: {:?}", info(c));
                out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 2));
            }
            // Time enough for the flusher to remove the tables, if it did not wait.
            let until = time::now() + Duration::from_millis(50);
            while time::now() < until {
                out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 2));
            }
            let i = lsm_info(c);
            assert!(i.drop_tables && i.tables == before.tables, "CPU {c}: removed before the record is durable: {i:?}");
            assert!(out.is_empty(), "CPU {c}: answered before it was durable: {out:?}");
            FAIL_NEXT[c].store(fails, Ordering::SeqCst);
            HOLD[c].store(false, Ordering::SeqCst);
            run_on(c, kick_here, 0).expect("run_on");
            let got = serve(&mut conn, &mut sh, &mut pipe, b"", |o| o.ends_with(b"\r\n"));
            if fails {
                assert_eq!(got, b"-ERR WAL I/O error: not durable\r\n", "CPU {c}");
                assert!(info(c).failed, "CPU {c}");
                let until = time::now() + Duration::from_millis(20);
                while time::now() < until {
                    block_on(YieldNow(false));
                }
                let i = lsm_info(c);
                assert!(i.tables == before.tables && !i.broken, "CPU {c}: removed after the log failed: {i:?}");
                restart_all();
                check_all(&want, "after a FLUSHALL that never became durable");
            } else {
                assert_eq!(got, b"+OK\r\n", "CPU {c}");
                wait_for(c, "table removal", |i| i.tables == 0 && !i.drop_tables);
                check_all(&gone, "after FLUSHALL");
                restart_all();
                check_all(&gone, "after FLUSHALL and a restart");
            }
        }
    }
}

/// A restart between a durable FLUSHALL and its table removal: recovery replays the FLUSHALL and removes the tables
/// before anything is served; a second restart finds none, and writes after it work.
#[test_case]
fn lsm_a_replayed_flushall_removes_the_tables_at_boot() {
    let _s = Session::start();
    hold_compactions();
    freeze_at_all(SMALL);
    let k = keys_all(80, "lsm-fa-boot");
    set_all(&k, 0);
    flush_all();
    for hold in &DROP_HOLD[..cpu_count()] {
        hold.store(true, Ordering::SeqCst);
    }
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
    let gone: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().map(|key| (key.clone(), None)).collect();
    check_all(&gone, "before the removal");
    for c in 0..cpu_count() {
        let i = lsm_info(c);
        assert!(i.drop_tables && i.tables > 0, "CPU {c}: {i:?}");
    }
    for round in 0..2 {
        restart_all();
        for c in 0..cpu_count() {
            let i = lsm_info(c);
            assert!(!i.drop_tables && i.tables == 0, "CPU {c}, restart {round}: {i:?}");
        }
        check_all(&gone, "after a restart");
    }
    set_all(&k[..4], 1);
    check_all(&[(k[0].clone(), Some(value(&k[0], 1)))], "a write after the restarts");
}

// ---------------------------------------------------------------------------------------------------------------------
// Compaction and the block cache (roadmap 7.4b-i): compactions merge the flushes' tables into levels while reads stay
// exact; a long overwrite run within the space bound; a compaction alongside a flush; FLUSHALL during a compaction;
// "disk full" only beyond the area, deletes and FLUSHALL then; repeated reads hit the cache, compacted tables' blocks
// go; a failed compaction write.

/// A core's range in the tests of a small table area: 36 MiB (the least whose log, a quarter, holds a whole batch)
/// lay out about 26 MiB of tables (51-page target tables), so tens of MiB of writes fill it and compact many times.
const SMALL_RANGE: u64 = 36 << 20;

fn kick_compactor_on(force: usize) -> u64 {
    lsm::kick_compactor_here(force != 0);
    0
}

/// Wakes core `c`'s compactor, forcing a compaction if `force`.
pub(super) fn kick_compactor(c: usize, force: bool) {
    run_on(c, kick_compactor_on, usize::from(force)).expect("run_on");
}

fn wake_compactor_on(_: usize) -> u64 {
    lsm::wake_compactor_here();
    0
}

/// Wakes core `c`'s compactor and nothing else: it looks at its parked state again (and arms its timer).
pub(super) fn wake_compactor(c: usize) {
    run_on(c, wake_compactor_on, 0).expect("run_on");
}

pub(super) fn set_cache_on(bytes: usize) -> u64 {
    lsm::set_cache_here(bytes);
    0
}

/// The `round` value of key `k`, `len` bytes.
fn value_of(k: &[u8], round: u32, len: usize) -> Vec<u8> {
    let mut v = format!("{}#{round}:", String::from_utf8_lossy(k)).into_bytes();
    v.resize(len, b'a' + (round % 26) as u8);
    v
}

/// SETs every `(key, value)` pipelined in chunks, each reply `+OK`.
fn set_pairs(pairs: &[(Vec<u8>, Vec<u8>)]) {
    for chunk in pairs.chunks(32) {
        let mut input = Vec::new();
        for (k, v) in chunk {
            input.extend(cmd(&[b"SET", k, v]));
        }
        expect(&input, &b"+OK\r\n".repeat(chunk.len()), "SET");
    }
}

/// Waits until core `c` has committed more than `n` compactions and none runs (and no store waits for its flush).
pub(super) fn wait_compactions(c: usize, n: u64) -> LsmInfo {
    wait_for(c, "compactions", |i| i.stats.compactions > n && !i.compacting && i.frozen == 0)
}

/// Several rounds of overwrites and deletes over every core: flushes compact into levels below L0 (L0 stays under
/// its stop), and every key reads back exactly, from tables of several levels, before and after a restart and after
/// forced compactions; DBSIZE counts what is live.
#[test_case]
fn lsm_compactions_merge_tables_and_reads_stay_exact() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let cores = cpu_count();
    let k = keys_all(240, "lsm-cmp");
    let mut want: Vec<Option<Vec<u8>>> = vec![None; k.len()];
    for round in 0..6u32 {
        // Every key in round 0, then a moving half, then deletes of a moving sixth.
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = k
            .iter()
            .enumerate()
            .filter(|(i, _)| round == 0 || (i + round as usize) % 2 == 0)
            .map(|(_, key)| (key.clone(), value_of(key, round, 400 + 40 * round as usize)))
            .collect();
        set_pairs(&pairs);
        for (key, v) in &pairs {
            let i = k.iter().position(|x| x == key).unwrap_or(0);
            want[i] = Some(v.clone());
        }
        let dels: Vec<usize> = (0..k.len()).filter(|i| (i + round as usize) % 6 == 0 && want[*i].is_some()).collect();
        for chunk in dels.chunks(16) {
            let mut input = Vec::new();
            for &i in chunk {
                input.extend(cmd(&[b"DEL", &k[i]]));
            }
            expect(&input, &int(1).repeat(chunk.len()), "DEL");
            for &i in chunk {
                want[i] = None;
            }
        }
    }
    let model: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().cloned().zip(want.iter().cloned()).collect();
    for c in 0..cores {
        let i = wait_compactions(c, 0);
        assert!(i.levels_pages > 0 && i.l0 < 12, "CPU {c}: nothing below L0, or L0 at its stop: {i:?}");
        assert!(!i.disk_full && !i.broken && i.stats.compactions_stale == 0, "CPU {c}: {i:?}");
        assert!(i.stats.compact_written_bytes > 0 && i.stats.compact_read_bytes > 0, "CPU {c}: {i:?}");
    }
    check_all(&model, "with compactions");
    let live = want.iter().filter(|v| v.is_some()).count();
    expect(&cmd(&[b"DBSIZE"]), &int(live as i64), "DBSIZE");
    restart_all();
    check_all(&model, "after a restart");
    flush_all();
    for c in 0..cores {
        let before = lsm_info(c).stats.compactions;
        kick_compactor(c, true);
        // A core whose data is all in one bottom table has nothing to compact.
        let i = wait_for(c, "the forced compaction", |i| {
            !i.compacting && i.frozen == 0 && (i.stats.compactions > before || i.l0 == 0)
        });
        assert!(!i.disk_full, "CPU {c}: a forced compaction with nothing to do made the core full: {i:?}");
        info!(
            "lsm test: CPU {c}: {} compactions, {} KiB read, {} KiB written, {} ms (max {} ms); {} tables, L0 {}, \
             levels {} pages",
            i.stats.compactions,
            i.stats.compact_read_bytes >> 10,
            i.stats.compact_written_bytes >> 10,
            i.stats.compact_ns / 1_000_000,
            i.stats.compact_max_ns / 1_000_000,
            i.tables,
            i.l0,
            i.levels_pages
        );
    }
    check_all(&model, "after forced compactions");
    expect(&cmd(&[b"DBSIZE"]), &int(live as i64), "DBSIZE after compactions");
}

/// A long overwrite run on one core with the live data at about 40 % of a small table area: writes three times the
/// area (twice in debug builds, which run it about 3x slower: the area is full of overwritten copies after the first
/// pass already; xtask's e2e overwrite run flushes 3x a larger area) with no "disk full", no compaction refused, and
/// the pages of the levels below L0 within the 7.4a bound at every check: 1.5 x the live data (its keys and values in
/// pages) plus two target tables. Every key reads back.
#[test_case]
fn lsm_a_long_overwrite_run_stays_within_the_space_bound() {
    let _s = Session::start_with_range(SMALL_RANGE);
    let me = get_cpu_id();
    run_on(me, freeze_at_here, 128 << 10).expect("run_on");
    let i0 = lsm_info(me);
    let (area, target) = (i0.area_pages, i0.target_pages);
    const LEN: usize = 4000;
    let probe = keys_of(me, 1, "lsm-ow").remove(0);
    let n = (area as usize * PAGE_BYTES * 2 / 5) / (LEN + probe.len());
    let k = keys_of(me, n, "lsm-ow");
    let live_bytes: usize = k.iter().map(|key| key.len() + LEN).sum();
    let live = live_bytes.div_ceil(PAGE_BYTES) as u64;
    let bound = live * 3 / 2 + 2 * target;
    // Debug: one pass over the area (the space bound and compactions keep up); release (also run by ci) and
    // e2e's overwrite run write three, where the level stall (`STALL_SCORE`) is needed to stay within the bound.
    let goal = if cfg!(debug_assertions) { 1 } else { 3 } * area * PAGE_BYTES as u64;
    let t0 = time::now();
    let (mut round, mut worst, mut max_used, mut checks) = (0u32, 0f64, 0u64, 0u64);
    while lsm_info(me).stats.flushed_bytes < goal {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = k.iter().map(|key| (key.clone(), value_of(key, round, LEN))).collect();
        for chunk in pairs.chunks(32) {
            set_pairs(chunk);
            let i = lsm_info(me);
            assert!(!i.disk_full && !i.broken, "round {round}: {i:?}");
            assert!(
                i.levels_pages <= bound,
                "round {round}: {} pages below L0 for {live} live (bound {bound}): {i:?}",
                i.levels_pages
            );
            worst = worst.max(i.levels_pages as f64 / live as f64);
            max_used = max_used.max(i.used_pages);
            checks += 1;
        }
        round += 1;
        assert!(time::now().saturating_duration_since(t0) < Duration::from_secs(600), "too slow: {:?}", lsm_info(me));
    }
    let i = wait_for(me, "the last flushes", |i| i.frozen == 0 && !i.compacting);
    let s = i.stats;
    assert!(s.compactions >= 10, "{s:?}");
    assert_eq!((s.compactions_refused, s.disk_fulls, s.refused), (0, 0, 0), "{s:?}");
    info!(
        "lsm test: overwrite run: {} keys ({live} live pages, {:.0} % of {area}), {round} rounds, {} MiB flushed in {} \
         flushes, {} compactions ({} forced refusals), write amplification {:.1}, worst {worst:.2}x live below L0 \
         over {checks} checks (bound {bound} pages), at most {max_used} pages used, {} ms",
        k.len(),
        live as f64 * 100.0 / area as f64,
        s.flushed_bytes >> 20,
        s.flushes,
        s.compactions,
        s.flushes_refused,
        (s.flushed_bytes + s.compact_written_bytes) as f64 / s.flushed_bytes.max(1) as f64,
        time::now().saturating_duration_since(t0).as_millis()
    );
    let last = round - 1;
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
        k.iter().step_by(5).map(|key| (key.clone(), Some(value_of(key, last, LEN)))).collect();
    check_all(&want, "after the overwrite run");
}

/// Bytes of a table page.
const PAGE_BYTES: usize = 4096;

/// Writes rounds of `k` on core `c` (frozen and flushed as they go) until its compactor is paused inside a
/// compaction (`COMPACT_PAUSE`); the last values written.
fn write_until_paused(c: usize, k: &[Vec<u8>]) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    lsm::COMPACT_PAUSE[c].store(true, Ordering::SeqCst);
    let deadline = time::now() + Duration::from_secs(20);
    let mut round = 0u32;
    let mut want = Vec::new();
    while !lsm::COMPACT_PAUSED[c].load(Ordering::SeqCst) {
        assert!(time::now() < deadline, "CPU {c}: no compaction began: {:?}", lsm_info(c));
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = k.iter().map(|key| (key.clone(), value_of(key, round, 512))).collect();
        set_pairs(&pairs);
        run_on(c, freeze_now_here, 0).expect("run_on");
        want = pairs.into_iter().map(|(k, v)| (k, Some(v))).collect();
        round += 1;
        block_on(YieldNow(false));
    }
    want
}

/// A compaction runs alongside a flush: while one is held inside its merge, a store freezes and its flush commits
/// (into L0, the compaction's inputs untouched); released, the compaction commits too, and every key reads its last
/// value, also after a restart.
#[test_case]
fn lsm_a_compaction_runs_alongside_a_flush() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 48, "lsm-along");
    write_until_paused(me, &k);
    let i = lsm_info(me);
    assert!(i.compacting, "{i:?}");
    // New values in a flush that commits while the compaction is held.
    let fresh: Vec<(Vec<u8>, Vec<u8>)> = k.iter().map(|key| (key.clone(), value_of(key, 1000, 300))).collect();
    set_pairs(&fresh);
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    let during = wait_for(me, "a flush during the compaction", |j| j.stats.flushes > i.stats.flushes && j.frozen == 0);
    assert!(during.compacting && during.l0 >= 1, "{during:?}");
    lsm::COMPACT_PAUSE[me].store(false, Ordering::SeqCst);
    let after = wait_compactions(me, i.stats.compactions);
    assert!(!after.broken && after.stats.compactions_stale == 0, "{after:?}");
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> = fresh.into_iter().map(|(k, v)| (k, Some(v))).collect();
    check_all(&want, "after the compaction");
    restart_all();
    check_all(&want, "after a restart");
}

/// A flush stalled behind a compaction that finds no room (every compaction stops `NoRoom`: `COMPACT_NOROOM`) with
/// no cleanup worth trying: the stall is waived and the flush goes ahead, instead of the compactor retrying the same
/// pick on every wake of the stalled flusher while the flush waits for ever (seen under load in
/// `lsm_disk_full_only_beyond_the_area_deletes_and_flushall_then`); once compactions fit again they commit.
#[test_case]
fn lsm_a_stalled_flush_behind_a_compaction_without_room_goes_ahead() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 48, "lsm-waive");
    lsm::COMPACT_NOROOM[me].store(true, Ordering::SeqCst);
    let mut round = 0u32;
    let deadline = time::now() + Duration::from_secs(20);
    let write = |round: u32| {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = k.iter().map(|key| (key.clone(), value_of(key, round, 512))).collect();
        set_pairs(&pairs);
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    };
    // Tables until a compaction is due and was refused.
    while lsm_info(me).stats.compactions_refused == 0 {
        assert!(time::now() < deadline, "no compaction was tried: {:?}", lsm_info(me));
        write(round);
        wait_for(me, "a flush", |i| i.frozen == 0);
        round += 1;
    }
    let before = lsm_info(me).stats;
    lsm::STALL_FORCE[me].store(true, Ordering::SeqCst);
    write(round);
    let i = wait_for(me, "the stalled flush to go ahead", |i| i.frozen == 0);
    assert!(i.stats.stall_waivers > before.stall_waivers, "{i:?}");
    idle_ms(300);
    let i = lsm_info(me);
    assert!(
        i.stats.compactions_refused - before.compactions_refused < 10,
        "the compactor retried a pick without room: {i:?}"
    );
    lsm::STALL_FORCE[me].store(false, Ordering::SeqCst);
    lsm::COMPACT_NOROOM[me].store(false, Ordering::SeqCst);
    // A flush commit is the change the compactor waits for.
    write(round + 1);
    wait_compactions(me, i.stats.compactions);
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
        k.iter().map(|key| (key.clone(), Some(value_of(key, round + 1, 512)))).collect();
    check_all(&want, "after the compactions");
}

/// The waiver covers one flush: deletes that a waived flush lands make a cleanup worth it, and the next stalled
/// store waits for that cleanup (tried once, out of room again under `COMPACT_NOROOM`) before a second waiver lets
/// it go; a waiver that stayed would let it flush at once with no cleanup tried.
#[test_case]
fn lsm_deletes_a_waived_flush_lands_get_their_cleanup_before_the_next_waiver() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 24, "lsm-waive-del");
    let mut round = 0u32;
    let deadline = time::now() + Duration::from_secs(20);
    let write = |round: u32| {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = k.iter().map(|key| (key.clone(), value_of(key, round, 512))).collect();
        set_pairs(&pairs);
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    };
    // A level below L0 (the cleanup's bottom), then tables until a compaction is due and refused for room.
    while lsm_info(me).stats.compactions == 0 {
        assert!(time::now() < deadline, "no compaction committed: {:?}", lsm_info(me));
        write(round);
        wait_for(me, "a flush", |i| i.frozen == 0);
        round += 1;
    }
    wait_for(me, "the compactions' end", |i| !i.compacting && i.frozen == 0);
    lsm::COMPACT_NOROOM[me].store(true, Ordering::SeqCst);
    while lsm_info(me).stats.compactions_refused == 0 {
        assert!(time::now() < deadline, "no compaction was tried: {:?}", lsm_info(me));
        write(round);
        wait_for(me, "a flush", |i| i.frozen == 0);
        round += 1;
    }
    let before = lsm_info(me).stats;
    lsm::STALL_FORCE[me].store(true, Ordering::SeqCst);
    // The deletes wait in a stalled store: no cleanup is worth it yet, so the stall is waived.
    del_all(&k.iter().collect::<Vec<_>>(), "DEL");
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    let i = wait_for(me, "the deletes' flush", |i| i.frozen == 0);
    assert!(
        i.stats.stall_waivers == before.stall_waivers + 1 && i.stats.cleanups == before.cleanups,
        "the deletes' flush: {i:?}"
    );
    // Landed, they are worth a cleanup: the next store waits for it (one try, then the retry's waiver).
    write(round);
    let j = wait_for(me, "the next flush", |j| j.frozen == 0 && j.stats.flushes > i.stats.flushes);
    assert!(
        j.stats.cleanups == i.stats.cleanups + 1 && j.stats.stall_waivers == i.stats.stall_waivers + 1,
        "no cleanup before the second waiver (before {:?}): {j:?}",
        i.stats
    );
    lsm::STALL_FORCE[me].store(false, Ordering::SeqCst);
    lsm::COMPACT_NOROOM[me].store(false, Ordering::SeqCst);
    write(round + 1);
    wait_compactions(me, j.stats.compactions);
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
        k.iter().map(|key| (key.clone(), Some(value_of(key, round + 1, 512)))).collect();
    check_all(&want, "after the compactions");
}

/// After a waived flush the stall holds again: with every compaction out of room (`COMPACT_NOROOM`), L0 reaches
/// `l0_stop` and each flush past it takes a waiver of its own (the store first stalls, the compactor tries again).
#[test_case]
fn lsm_each_flush_past_l0_stop_takes_its_own_waiver() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 8, "lsm-waive-l0");
    let stop = 12;
    lsm::COMPACT_NOROOM[me].store(true, Ordering::SeqCst);
    let mut round = 0u8;
    while lsm_info(me).l0 < stop {
        assert!(round < 2 * stop as u8, "L0 never reached its stop: {:?}", lsm_info(me));
        set_all(&k, round);
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
        wait_for(me, "a flush", |i| i.frozen == 0);
        round += 1;
    }
    let before = lsm_info(me);
    assert_eq!(before.stats.stall_waivers, 0, "waived below the stop: {before:?}");
    const PAST: u64 = 3;
    for _ in 0..PAST {
        set_all(&k, round);
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
        wait_for(me, "a flush past the stop", |i| i.frozen == 0);
        round += 1;
    }
    let i = lsm_info(me);
    assert!(
        i.stats.stall_waivers == PAST
            && i.stats.flush_stalls >= before.stats.flush_stalls + PAST
            && i.l0 == stop + PAST as usize,
        "a waiver outlived its flush (before {:?}): {i:?}",
        before.stats
    );
    lsm::COMPACT_NOROOM[me].store(false, Ordering::SeqCst);
    kick_compactor(me, false);
    let i = wait_for(me, "L0 under its stop", |i| i.l0 < stop && !i.compacting);
    assert!(!i.broken && !i.disk_full, "{i:?}");
    check_all(&k.iter().map(|key| (key.clone(), Some(value(key, round - 1)))).collect::<Vec<_>>(), "after the stall");
}

/// FLUSHALL while a compaction is held inside its merge: the tables are removed at once, the compaction goes stale
/// (abandoned, its outputs freed) instead of committing; nothing comes back, also after a restart.
#[test_case]
fn lsm_flushall_during_a_compaction() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 48, "lsm-fa-cmp");
    write_until_paused(me, &k);
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
    expect(&cmd(&[b"DBSIZE"]), &int(0), "DBSIZE");
    let removed = wait_for(me, "the removal", |i| i.tables == 0 && !i.drop_tables);
    assert!(removed.compacting, "the compaction ended before FLUSHALL: {removed:?}");
    // No compaction begins after it (a begin reclaims too) and no write runs: only its own end may give the pages
    // back.
    lsm::COMPACT_HOLD[me].store(true, Ordering::SeqCst);
    lsm::COMPACT_PAUSE[me].store(false, Ordering::SeqCst);
    wait_for(me, "a stale compaction", |i| i.stats.compactions_stale >= 1 && !i.compacting);
    idle_ms(50);
    let i = lsm_info(me);
    // Its outputs freed, and the removed tables only its inputs held given back by its end (no read runs here to
    // reclaim them).
    assert!(i.tables == 0 && !i.broken && i.used_pages == 0 && i.reclaiming == 0, "pages not freed: {i:?}");
    lsm::COMPACT_HOLD[me].store(false, Ordering::SeqCst);
    run_on(me, kick_compactor_on, 0).expect("run_on");
    let gone: Vec<(Vec<u8>, Option<Vec<u8>>)> = k.iter().map(|key| (key.clone(), None)).collect();
    check_all(&gone, "after FLUSHALL");
    let after = keys_of(me, 8, "lsm-fa-cmp-after");
    set_pairs(&after.iter().map(|key| (key.clone(), value_of(key, 7, 64))).collect::<Vec<_>>());
    flush_all();
    restart_all();
    check_all(&gone, "after a restart");
    expect(&cmd(&[b"DBSIZE"]), &int(after.len() as i64), "DBSIZE after the restart");
}

/// Writes of new keys beyond the small table area end in `-ERR disk full` (only once the live data exceeds 40 % of
/// it); then writes that add data are refused at once while DEL is accepted, every acknowledged key reads back; once
/// three quarters of the data is deleted writes are accepted again; FLUSHALL frees the area so writes, flushes and
/// compactions go on.
#[test_case]
fn lsm_disk_full_only_beyond_the_area_deletes_and_flushall_then() {
    let _s = Session::start_with_range(SMALL_RANGE);
    let me = get_cpu_id();
    run_on(me, freeze_at_here, 512 << 10).expect("run_on");
    let area = lsm_info(me).area_pages;
    const LEN: usize = 4000;
    let full = DISK_FULL;
    let k = keys_of(me, area as usize * PAGE_BYTES / LEN * 2, "lsm-dfull");
    let acked = fill_until_full(me, &k, LEN);
    let i = lsm_info(me);
    let live: usize = acked.iter().map(|&j| k[j].len() + LEN).sum();
    info!(
        "lsm test: disk full after {} keys, {:.0} % of the area ({} pages) live; {} pages used, headroom {}, {} \
         flushes refused, {} into the headroom, {} compactions",
        acked.len(),
        live as f64 * 100.0 / (area as usize * PAGE_BYTES) as f64,
        area,
        i.used_pages,
        i.headroom,
        i.stats.flushes_refused,
        i.stats.flushes_headroom,
        i.stats.compactions
    );
    assert!(i.disk_full && live * 5 > area as usize * PAGE_BYTES * 2, "full below 40 %: {i:?}");
    let flushes_at_full = i.stats.flushes;
    // Writes that add data are refused at once; DEL is accepted.
    let next = &k[acked.len() + 1];
    expect(&cmd(&[b"SET", next, b"x"]), full, "SET while full");
    expect(&cmd(&[b"APPEND", &k[acked[0]], b"x"]), full, "APPEND while full");
    // DEL three quarters of the live data: accepted while full (and durable as any write).
    let ndel = acked.len() * 3 / 4;
    let dels: Vec<&Vec<u8>> = acked.iter().take(ndel).map(|&j| &k[j]).collect();
    del_all(&dels, "DEL while full");
    let mut want: Vec<(Vec<u8>, Option<Vec<u8>>)> = dels.iter().step_by(5).map(|key| ((*key).clone(), None)).collect();
    want.extend(acked.iter().skip(ndel).step_by(7).map(|&j| (k[j].clone(), Some(value_of(&k[j], 0, LEN)))));
    check_all(&want, "while full");
    // The live data now fills about a fifth of the area: writes must be accepted again (roadmap 7.4b-i: no "disk
    // full" while live data fits) once compactions drop the deleted values, without a FLUSHALL. Checked at the end
    // so the FLUSHALL part below runs either way.
    let resumed = writes_come_back(me, &k[acked.len() + 2]);
    // The deletes' tables overlap every bottom table: room came back through cleanups (`lsm` compaction docs). Full
    // may end before the cleanup's final drop: let it finish.
    let cleaned = if resumed.is_none() {
        wait_for(me, "the cleanup's end", |i| !i.compacting && i.frozen == 0 && i.stats.cleanups > 0).stats
    } else {
        lsm_info(me).stats
    };
    info!(
        "lsm test: after the deletes: {} cleanups, {} steps, {} done; resumed: {}",
        cleaned.cleanups,
        cleaned.cleanup_steps,
        cleaned.cleanups_done,
        resumed.is_none()
    );
    // Full again (a floor over the whole area) once every delete is in the tables and the cleanups they are worth
    // ran (deletes flushed during the first one may be worth another), then one more flush with a few deletes: the
    // tombstones a shadow-mode cleanup ran against stay above the bottom level and do not count again, so no further
    // pass rewrites the bottom level.
    let again = resumed.is_none().then(|| {
        lsm::FLOOR_PAGES[me].store(area * 2, Ordering::SeqCst);
        run_on(me, freeze_now_here, 0).expect("run_on");
        wait_for(me, "full again", |i| i.disk_full && i.frozen == 0 && !i.compacting);
        idle_ms(300);
        let cleaned = wait_for(me, "the cleanups' end", |i| i.frozen == 0 && !i.compacting).stats;
        let more: Vec<&Vec<u8>> = acked.iter().skip(ndel).take(2).map(|&j| &k[j]).collect();
        del_all(&more, "DEL after the cleanup");
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
        wait_for(me, "full again", |i| i.disk_full && i.frozen == 0 && !i.compacting);
        idle_ms(300);
        let i = lsm_info(me);
        lsm::FLOOR_PAGES[me].store(0, Ordering::SeqCst);
        (cleaned, i)
    });
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL while full");
    // A compaction running at the FLUSHALL holds the removed tables' pages until it ends (stale, its end gives
    // them back): a flush that ends before it may find the area full again.
    let i = wait_for(me, "FLUSHALL done", |i| {
        i.tables == 0 && !i.drop_tables && !i.disk_full && i.frozen == 0 && !i.compacting && i.reclaiming == 0
    });
    assert!(i.stats.disk_fulls >= 1 && !i.broken, "{i:?}");
    expect(&cmd(&[b"SET", next, b"now"]), b"+OK\r\n", "SET after FLUSHALL");
    expect(&cmd(&[b"GET", next]), &bulk(b"now"), "GET after FLUSHALL");
    // Flushes and compactions go on after the full state: L0 reaches its trigger and compacts.
    let before = lsm_info(me).stats;
    for round in 1..=4u32 {
        set_pairs(&k[..8].iter().map(|key| (key.clone(), value_of(key, round, 64))).collect::<Vec<_>>());
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
        wait_for(me, "a flush after FLUSHALL", |i| i.frozen == 0);
    }
    let i = wait_compactions(me, before.compactions);
    assert!(i.stats.flushes >= before.flushes + 4 && !i.disk_full, "{i:?}");
    check_all(&k[..8].iter().map(|key| (key.clone(), Some(value_of(key, 4, 64)))).collect::<Vec<_>>(), "refilled");
    assert!(
        resumed.is_none(),
        "writes stayed refused for 10 s after three quarters of the live data was deleted: {:?}",
        resumed
    );
    // The deletes reached the tables while full: flushes landed (into the headroom when they had to: with the floor
    // kept for the stores that wait they may fit outside it).
    assert!(cleaned.flushes > flushes_at_full, "no flush landed while full: {cleaned:?}");
    assert!(
        cleaned.cleanups > 0 && cleaned.cleanup_steps > 0 && cleaned.cleanups_done > 0,
        "no cleanup ran to its end after the deletes: {cleaned:?}"
    );
    let (settled, again) = again.expect("checked above");
    assert!(
        again.disk_full
            && again.stats.cleanups == settled.cleanups
            && again.stats.cleanup_steps == settled.cleanup_steps,
        "a cleanup ran again over the same tombstones: {again:?} after {settled:?}"
    );
}

pub(super) const DISK_FULL: &[u8] = b"-ERR disk full: no room to flush, write refused\r\n";

/// SETs of `len`-byte values of `k` on this core (16 to a pipeline) until one is refused `-ERR disk full`: the
/// indexes of the acknowledged ones.
fn fill_until_full(me: usize, k: &[Vec<u8>], len: usize) -> Vec<usize> {
    let mut acked: Vec<usize> = Vec::new();
    for (n, chunk) in k.chunks(16).enumerate() {
        let mut input = Vec::new();
        for key in chunk {
            input.extend(cmd(&[b"SET", key, &value_of(key, 0, len)]));
        }
        let (mut conn, mut sh) = setup();
        let mut pipe = MemPipe::new(1 << 16, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &input, n_replies(chunk.len()));
        let replies = replies(&out).expect("replies");
        let mut refused = false;
        for (j, r) in replies.iter().enumerate() {
            if r.as_slice() == b"+OK\r\n" {
                acked.push(n * 16 + j);
            } else {
                assert_eq!(r.as_slice(), DISK_FULL, "SET {}", n * 16 + j);
                refused = true;
            }
        }
        if refused {
            return acked;
        }
    }
    panic!("never full: {:?}", lsm_info(me));
}

/// DEL of every key in `keys` (64 to a pipeline), each deleting one.
fn del_all(keys: &[&Vec<u8>], what: &str) {
    for chunk in keys.chunks(64) {
        let mut input = Vec::new();
        for key in chunk {
            input.extend(cmd(&[b"DEL", key]));
        }
        expect(&input, &int(1).repeat(chunk.len()), what);
    }
}

/// Retries a SET of `probe` refused `-ERR disk full` for up to 10 s: `None` once accepted (and read back), else the
/// core's state.
fn writes_come_back(me: usize, probe: &[u8]) -> Option<LsmInfo> {
    let deadline = time::now() + Duration::from_secs(10);
    loop {
        let (mut conn, mut sh) = setup();
        let mut pipe = MemPipe::new(1 << 16, usize::MAX);
        let out = serve(&mut conn, &mut sh, &mut pipe, &cmd(&[b"SET", probe, b"back"]), n_replies(1));
        if out.as_slice() == b"+OK\r\n" {
            expect(&cmd(&[b"GET", probe]), &bulk(b"back"), "GET after the deletes");
            return None;
        }
        assert_eq!(out.as_slice(), DISK_FULL, "SET after the deletes");
        if time::now() >= deadline {
            return Some(lsm_info(me));
        }
        idle_ms(20);
    }
}

/// Lets the cores' tasks run for `ms` milliseconds.
fn idle_ms(ms: u64) {
    let until = time::now() + Duration::from_millis(ms);
    while time::now() < until {
        block_on(YieldNow(false));
    }
}

/// Full through the floor (a flush commit left fewer free pages than it) with no store waiting and the compactor
/// idle: no flush or compaction is coming, so the DELs that follow must freeze the active store themselves (once
/// worth a cleanup) for writes to come back without a FLUSHALL.
#[test_case]
fn lsm_deletes_end_a_full_state_entered_with_no_store_waiting() {
    let _s = Session::start_with_range(SMALL_RANGE);
    let me = get_cpu_id();
    run_on(me, freeze_at_here, 512 << 10).expect("run_on");
    let area = lsm_info(me).area_pages;
    lsm::FLOOR_PAGES[me].store(area / 2, Ordering::SeqCst);
    const LEN: usize = 4000;
    let k = keys_of(me, area as usize * PAGE_BYTES / LEN, "lsm-dfloor");
    let mut acked = fill_until_full(me, &k, LEN);
    // Held full (a floor over the whole area) until the compactor and the flusher are idle; compactions may have
    // ended the state since the refusal: a flush commit enters it again.
    lsm::FLOOR_PAGES[me].store(area * 2, Ordering::SeqCst);
    if !lsm_info(me).disk_full {
        let extra = acked.len() + 1;
        expect(&cmd(&[b"SET", &k[extra], &value_of(&k[extra], 0, LEN)]), b"+OK\r\n", "SET after full ended");
        acked.push(extra);
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    }
    wait_for(me, "an idle full core", |i| i.disk_full && i.frozen == 0 && !i.compacting);
    idle_ms(200);
    let i = lsm_info(me);
    assert!(i.disk_full && i.frozen == 0 && !i.compacting, "the core did not stay idle: {i:?}");
    // The floor at the free pages now: room comes back only through what a cleanup drops for the deletes.
    lsm::FLOOR_PAGES[me].store(area - i.used_pages, Ordering::SeqCst);
    let ndel = acked.len() * 3 / 4;
    let dels: Vec<&Vec<u8>> = acked.iter().take(ndel).map(|&j| &k[j]).collect();
    del_all(&dels, "DEL while full");
    let resumed = writes_come_back(me, &k[acked.len() + 2]);
    let after = lsm_info(me);
    info!(
        "lsm test: full at {} of {area} pages used, {} keys, {} deleted: {} freezes, {} cleanups ({} steps) after; \
         writes back: {}",
        i.used_pages,
        acked.len(),
        ndel,
        after.stats.freezes - i.stats.freezes,
        after.stats.cleanups - i.stats.cleanups,
        after.stats.cleanup_steps - i.stats.cleanup_steps,
        resumed.is_none()
    );
    assert!(resumed.is_none(), "writes stayed refused for 10 s after the deletes: {resumed:?}");
    assert!(after.stats.cleanup_steps > i.stats.cleanup_steps, "no cleanup ran: {after:?}");
    let mut want: Vec<(Vec<u8>, Option<Vec<u8>>)> = dels.iter().step_by(5).map(|key| ((*key).clone(), None)).collect();
    want.extend(acked.iter().skip(ndel).step_by(7).map(|&j| (k[j].clone(), Some(value_of(&k[j], 0, LEN)))));
    check_all(&want, "after the deletes");
}

/// The block cache on the read path: a repeated read of a table-only key hits (no block read); a compaction drops
/// its inputs' blocks (the next read goes to the disk again); with the cache off every read goes to the disk; FLUSHALL
/// drops the removed tables' blocks.
#[test_case]
fn lsm_block_cache_hits_and_drops_compacted_tables() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    hold_compactions();
    let me = get_cpu_id();
    let k = keys_of(me, 40, "lsm-cache");
    set_all(&k, 0);
    flush_all();
    restart_all();
    let get = |key: &Vec<u8>| expect(&cmd(&[b"GET", key]), &bulk(&value(key, 0)), "GET");
    let s0 = lsm_info(me).stats;
    get(&k[3]);
    let s1 = lsm_info(me).stats;
    assert!(s1.blocks_read > s0.blocks_read && s1.cache_inserts > s0.cache_inserts, "a miss: {s1:?}");
    get(&k[3]);
    let s2 = lsm_info(me).stats;
    assert_eq!(s2.blocks_read, s1.blocks_read, "a repeated read read a block: {s2:?}");
    assert!(s2.cache_hits > s1.cache_hits, "{s2:?}");
    assert!(lsm_info(me).cached_blocks >= 1);
    // A compaction of every table drops their blocks.
    COMPACT_HOLD[me].store(false, Ordering::SeqCst);
    kick_compactor(me, true);
    let i = wait_compactions(me, s2.compactions);
    assert_eq!(i.cached_blocks, 0, "blocks of compacted tables are still cached: {i:?}");
    get(&k[3]);
    let s3 = lsm_info(me).stats;
    assert!(s3.blocks_read > s2.blocks_read, "{s3:?}");
    // No cache: every read goes to the disk.
    run_on(me, set_cache_on, 0).expect("run_on");
    get(&k[3]);
    get(&k[3]);
    let s4 = lsm_info(me).stats;
    assert_eq!((s4.blocks_read - s3.blocks_read, s4.cache_hits), (2, 0), "{s4:?}");
    assert_eq!(lsm_info(me).cached_blocks, 0);
    check_all(&k.iter().map(|key| (key.clone(), Some(value(key, 0)))).collect::<Vec<_>>(), "without a cache");
    // A cache again; FLUSHALL drops the removed tables' blocks with them.
    run_on(me, set_cache_on, 1 << 20).expect("run_on");
    get(&k[3]);
    get(&k[3]);
    let i = lsm_info(me);
    assert!(i.cached_blocks >= 1 && i.stats.cache_hits >= 1, "{i:?}");
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL");
    let i = wait_for(me, "the removal", |i| i.tables == 0 && !i.drop_tables);
    assert_eq!(i.cached_blocks, 0, "blocks of removed tables are still cached: {i:?}");
    expect(&cmd(&[b"GET", &k[3]]), b"$-1\r\n", "GET after FLUSHALL");
}

/// A compaction whose table write fails breaks the engine (no more flushes or compactions; logged), reads keep
/// working, and a restart recovers every acknowledged key from the tables it had (the failed outputs unnamed).
#[test_case]
fn lsm_a_failed_compaction_write_breaks_the_engine() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    hold_compactions();
    let k = keys_of(me, 60, "lsm-cfail");
    set_all(&k, 0);
    flush_all();
    set_all(&k[..30], 1);
    flush_all();
    lsm::COMPACT_FAIL[me].store(true, Ordering::SeqCst);
    COMPACT_HOLD[me].store(false, Ordering::SeqCst);
    kick_compactor(me, true);
    let i = wait_for(me, "a broken engine", |i| i.broken && !i.compacting);
    assert!(!lsm::COMPACT_FAIL[me].load(Ordering::SeqCst) && i.stats.compactions == 0, "{i:?}");
    let want: Vec<(Vec<u8>, Option<Vec<u8>>)> =
        k.iter().enumerate().map(|(j, key)| (key.clone(), Some(value(key, u8::from(j < 30))))).collect();
    check_all(&want, "with the engine broken");
    restart_all();
    assert!(!lsm_info(me).broken);
    check_all(&want, "after a restart");
    kick_compactor(me, true);
    wait_compactions(me, 0);
    check_all(&want, "after a compaction");
}

/// A compaction breaks the engine while a write waits for a store slot behind flushes that stall (`STALL_FORCE`): the
/// flusher has nothing more to do, so the failure itself runs the parked part again (roadmap 8.1b), which ends with
/// the error.
#[test_case]
fn lsm_a_broken_engine_ends_the_parts_parked_for_a_flush() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let c = 1;
    hold_compactions();
    set_all(&keys_of(c, 40, "lsm-pbroke"), 0);
    flush_all();
    let other = keys_of(2, 1, "lsm-pbroke-o").remove(0);
    set_all(core::slice::from_ref(&other), 0);
    lsm::STALL_FORCE[c].store(true, Ordering::SeqCst);
    assert!(run_on(c, super::holds::fill_store_here, 0).expect("run_on") > 0);
    let parked = super::wal::jobs_stats(c).holds_parked;
    let k = keys_of(c, 1, "lsm-pbroke-k").remove(0);
    let del = cmd(&[b"DEL", &k, &other]);
    let mut sh = Shared::new();
    let mut cl = vec![Client::small(del)];
    drive_until(&mut cl, &mut sh, "the part parked", |_| super::wal::jobs_stats(c).holds_parked > parked);
    assert!(cl[0].out.is_empty(), "{:?}", cl[0].out);
    // No batch completes later: it would run the parked part again too.
    drive_until(&mut cl, &mut sh, "an idle log", |_| {
        let i = info(c);
        i.durable == i.appended && !i.in_flight && i.pending_records == 0
    });
    drive(&mut cl, &mut sh, 50);
    assert!(cl[0].out.is_empty(), "{:?}", cl[0].out);
    lsm::COMPACT_FAIL[c].store(true, Ordering::SeqCst);
    COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, true);
    wait_for(c, "a broken engine", |i| i.broken);
    drive_until(&mut cl, &mut sh, "the DEL's error", |cl| cl[0].out.ends_with(b"\r\n"));
    assert_eq!(cl[0].out, b"-ERR table read failed\r\n");
    check_all(&[(other.clone(), Some(value(&other, 0)))], "the walk went past a failed part");
}

/// Flushes stall at `l0_stop` L0 tables until a compaction catches up: with the compactor held, a core flushes one
/// table per freeze up to its stop, then a frozen store stays frozen (no flush, L0 not past its stop) however long it
/// waits; released, the compaction's commit wakes the flusher (nothing else does: no write, no kick of the flusher)
/// and the store flushes. Every key reads its last value.
#[test_case]
fn lsm_flushes_stall_at_l0_stop_until_a_compaction_commits() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    hold_compactions();
    let me = get_cpu_id();
    let k = keys_of(me, 8, "lsm-stall");
    let stop = 12;
    let mut round = 0u8;
    while lsm_info(me).l0 < stop {
        assert!(round < 2 * stop as u8, "L0 never reached its stop: {:?}", lsm_info(me));
        set_all(&k, round);
        assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
        wait_for(me, "a flush", |i| i.frozen == 0);
        round += 1;
    }
    assert_eq!(usize::from(round), stop, "a flush did not add one L0 table: {:?}", lsm_info(me));
    set_all(&k, round);
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    let before = lsm_info(me);
    // A small flush takes a few ms here; 200 ms of reactor passes give a flush that ignores the stop time to land.
    let until = time::now() + Duration::from_millis(200);
    while time::now() < until {
        block_on(YieldNow(false));
    }
    let i = lsm_info(me);
    assert!(i.frozen == 1 && i.l0 == stop && i.stats.flushes == before.stats.flushes, "flushed past L0's stop: {i:?}");
    assert!(i.stats.flush_stalls > before.stats.flush_stalls, "the stall was not counted: {i:?}");
    assert_eq!(i.stats.compactions, 0, "{i:?}");
    // Released: the compactor runs what is due (not forced) and its commit lets the stalled flush go.
    COMPACT_HOLD[me].store(false, Ordering::SeqCst);
    kick_compactor(me, false);
    let i = wait_for(me, "the stalled flush", |i| i.frozen == 0 && i.stats.flushes > before.stats.flushes);
    assert!(i.stats.compactions >= 1 && i.l0 < stop && !i.disk_full && !i.broken, "{i:?}");
    check_all(&k.iter().map(|key| (key.clone(), Some(value(key, round)))).collect::<Vec<_>>(), "after the stall");
}

/// A scan (DBSIZE) that took its version before a compaction keeps the compacted tables' extents from reuse until it
/// ends: with the readers held, a forced compaction commits and leaves its inputs reclaiming, flushes of new values
/// meanwhile take other pages, and the scan, released, reads the old tables intact (the exact count); its end gives
/// the pages back.
#[test_case]
fn lsm_a_scan_keeps_compacted_tables_until_it_ends() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    hold_compactions();
    let c = (get_cpu_id() + 1) % cpu_count();
    let k = keys_of(c, 64, "lsm-hold");
    set_all(&k, 0);
    flush_all();
    set_all(&k, 1);
    flush_all();
    assert!(lsm_info(c).l0 >= 2, "{:?}", lsm_info(c));
    lsm::READ_HOLD[c].store(true, Ordering::SeqCst);
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(4096, usize::MAX);
    let mut out = pump(&mut conn, &mut sh, &mut pipe, &cmd(&[b"DBSIZE"]), 2);
    let deadline = time::now() + Duration::from_secs(20);
    while lsm_info(c).jobs == 0 {
        assert!(time::now() < deadline, "the scan never waited for a reader: {:?}", lsm_info(c));
        out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 2));
    }
    COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, true);
    let i = wait_compactions(c, 0);
    assert!(i.reclaiming > 0 && i.l0 == 0, "the scan's tables were not kept: {i:?}");
    // New tables: none may take the held extents.
    for round in 2..4 {
        set_all(&k, round);
        flush_all();
    }
    let j = lsm_info(c);
    assert_eq!(j.reclaiming, i.reclaiming, "{j:?}");
    assert!(j.used_pages >= j.levels_pages + j.reclaiming, "{j:?}");
    out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 20));
    assert!(out.is_empty(), "DBSIZE answered with the readers held: {:?}", String::from_utf8_lossy(&out));
    lsm::READ_HOLD[c].store(false, Ordering::SeqCst);
    wake_readers(c);
    let got = serve(&mut conn, &mut sh, &mut pipe, b"", |o| o.ends_with(b"\r\n"));
    assert_eq!(got, int(k.len() as i64), "the scan over the compacted tables");
    let i = wait_for(c, "the held tables' pages", |i| i.reclaiming == 0 && i.jobs == 0);
    assert!(!i.broken, "{i:?}");
    check_all(&k.iter().map(|key| (key.clone(), Some(value(key, 3)))).collect::<Vec<_>>(), "after the scan");
}

/// A compaction refused `NoSpace` while no flush waited (test hook), then a flush refused for room (test hook): the
/// verdict is revisited, the forced compaction is refused too and the core ends full (not a hang with writes parked).
/// While full: SET gets `-ERR disk full` at once, DEL lands, a DEL that would leave the log less than a FLUSHALL's
/// record gets `-ERR disk full` (not Busy), and FLUSHALL lands with the log nearly full and ends the state.
#[test_case]
fn lsm_a_refused_flush_after_a_stuck_compaction_ends_full_and_flushall_lands() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    let me = get_cpu_id();
    let k = keys_of(me, 24, "lsm-stuck");
    set_all(&k, 0);
    flush_all();
    lsm::COMPACT_NOSPACE[me].store(true, Ordering::SeqCst);
    let s0 = lsm_info(me).stats;
    kick_compactor(me, false);
    let i = wait_for(me, "a refused compaction", |i| i.stats.compactions_refused > s0.compactions_refused);
    assert!(!i.disk_full && !i.broken, "full without a waiting flush: {i:?}");
    TABLE_LIMIT[me].store(i.used_pages.max(1), Ordering::SeqCst);
    set_all(&k, 1);
    assert_eq!(run_on(me, freeze_now_here, 0).expect("run_on"), 1);
    let i = wait_for(me, "the full state", |i| i.disk_full);
    assert!(i.stats.flushes_refused > s0.flushes_refused && i.frozen == 1 && !i.broken, "{i:?}");
    let full = b"-ERR disk full: no room to flush, write refused\r\n".as_slice();
    expect(&cmd(&[b"SET", &k[0], b"x"]), full, "SET while full");
    expect(&cmd(&[b"DEL", &k[1]]), &int(1), "DEL while full");
    crate::kv::wal::FREE_LIMIT[me].store(8, Ordering::SeqCst);
    expect(&cmd(&[b"DEL", &k[2]]), full, "DEL past the log's FLUSHALL reserve");
    expect(&cmd(&[b"FLUSHALL"]), b"+OK\r\n", "FLUSHALL with the log nearly full");
    crate::kv::wal::FREE_LIMIT[me].store(0, Ordering::SeqCst);
    TABLE_LIMIT[me].store(0, Ordering::SeqCst);
    lsm::COMPACT_NOSPACE[me].store(false, Ordering::SeqCst);
    let i = wait_for(me, "FLUSHALL done", |i| !i.disk_full && !i.drop_tables && i.tables == 0 && i.frozen == 0);
    assert!(i.stats.disk_fulls > s0.disk_fulls && !i.broken, "{i:?}");
    expect(&cmd(&[b"SET", &k[0], b"back"]), b"+OK\r\n", "SET after FLUSHALL");
    expect(&cmd(&[b"GET", &k[0]]), &bulk(b"back"), "GET after FLUSHALL");
}

/// Compaction faults (test hooks): an output that finds no room mid-way and memory running out abandon the
/// compaction (its outputs freed, counted as refused) without breaking the engine, and the next one commits; a
/// failing input read breaks the engine cleanly (logged, reads go on, a restart recovers every key).
#[test_case]
fn lsm_compaction_faults_abandon_or_break() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    hold_compactions();
    let me = get_cpu_id();
    let k = keys_of(me, 48, "lsm-fault");
    set_all(&k, 0);
    flush_all();
    set_all(&k[..24], 1);
    flush_all();
    COMPACT_HOLD[me].store(false, Ordering::SeqCst);
    let want = |round: u8| -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        k.iter().enumerate().map(|(j, key)| (key.clone(), Some(value(key, if j < 24 { round } else { 0 })))).collect()
    };
    for (fault, what) in [(lsm::FAULT_NOSPACE, "an abandoned compaction (no room)"), (lsm::FAULT_OOM, "(no memory)")] {
        let before = lsm_info(me);
        lsm::COMPACT_FAULT[me].store(fault, Ordering::SeqCst);
        kick_compactor(me, true);
        let i = wait_for(me, what, |i| i.stats.compactions_refused > before.stats.compactions_refused && !i.compacting);
        assert!(!i.broken && !i.disk_full && i.stats.compactions == before.stats.compactions, "{what}: {i:?}");
        assert_eq!(i.used_pages, before.used_pages, "{what}: its outputs were not freed: {i:?}");
    }
    let s = lsm_info(me).stats;
    kick_compactor(me, true);
    wait_compactions(me, s.compactions);
    check_all(&want(1), "after the abandoned compactions");
    // New L0 tables, then a compaction whose first read fails.
    set_all(&k[..24], 2);
    flush_all();
    lsm::COMPACT_FAULT[me].store(lsm::FAULT_READ, Ordering::SeqCst);
    kick_compactor(me, true);
    let i = wait_for(me, "a broken engine", |i| i.broken && !i.compacting);
    assert_eq!(i.stats.compactions, s.compactions + 1, "{i:?}");
    check_all(&want(2), "with the engine broken");
    restart_all();
    assert!(!lsm_info(me).broken);
    check_all(&want(2), "after a restart");
}

/// A point read whose block was asked for before a compaction installed (held right before its device read, test
/// hook) reads the old table, still held, and does not put the removed table's block back into the cache.
#[test_case]
fn lsm_a_read_across_a_compaction_does_not_cache_removed_blocks() {
    let _s = Session::start();
    freeze_at_all(SMALL);
    hold_compactions();
    let c = (get_cpu_id() + 1) % cpu_count();
    let k = keys_of(c, 32, "lsm-recache");
    set_all(&k, 0);
    flush_all();
    set_all(&k, 1);
    flush_all();
    lsm::READ_PAUSE[c].store(true, Ordering::SeqCst);
    let (mut conn, mut sh) = setup();
    let mut pipe = MemPipe::new(1 << 16, usize::MAX);
    let mut out = pump(&mut conn, &mut sh, &mut pipe, &cmd(&[b"GET", &k[5]]), 2);
    let deadline = time::now() + Duration::from_secs(20);
    while !lsm::READ_PAUSED[c].load(Ordering::SeqCst) {
        assert!(time::now() < deadline, "the read never reached its device read: {:?}", lsm_info(c));
        out.extend(pump(&mut conn, &mut sh, &mut pipe, b"", 2));
    }
    let before = lsm_info(c);
    COMPACT_HOLD[c].store(false, Ordering::SeqCst);
    kick_compactor(c, true);
    let i = wait_compactions(c, before.stats.compactions);
    assert!(i.reclaiming > 0 && i.cached_blocks == 0, "the read's tables were not kept: {i:?}");
    lsm::READ_PAUSE[c].store(false, Ordering::SeqCst);
    let want = bulk(&value(&k[5], 1));
    let got = [out.clone(), serve(&mut conn, &mut sh, &mut pipe, b"", |o| o.len() + out.len() >= want.len())].concat();
    assert_eq!(got, want, "the read across the compaction");
    let j = wait_for(c, "the read's end", |i| i.jobs == 0 && i.reclaiming == 0);
    assert_eq!(j.cached_blocks, 0, "a removed table's block came back into the cache: {j:?}");
    assert_eq!(j.stats.cache_inserts, before.stats.cache_inserts, "{j:?}");
    check_all(&k.iter().map(|key| (key.clone(), Some(value(key, 1)))).collect::<Vec<_>>(), "after the compaction");
}
