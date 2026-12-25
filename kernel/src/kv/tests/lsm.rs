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
    wal::{Session, info, pump, recover},
};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    kv::lsm::{self, FLUSH_HOLD, LsmInfo, TABLE_LIMIT},
    reactor::block_on,
    run_on,
    time::{self, Duration},
};

/// The freeze size of these tests: a few dozen 512-byte values.
const SMALL: usize = 32 << 10;

fn freeze_at_here(bytes: usize) -> u64 {
    lsm::set_freeze_at(bytes);
    0
}

fn freeze_now_here(_: usize) -> u64 {
    u64::from(lsm::freeze_now_here())
}

fn kick_flusher_here(_: usize) -> u64 {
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
fn lsm_info(c: usize) -> LsmInfo {
    let mut out: Option<LsmInfo> = None;
    run_on(c, info_here, &mut out as *mut Option<LsmInfo> as usize).expect("run_on");
    out.unwrap_or_else(|| panic!("CPU {c} has no engine"))
}

/// Every core freezes at `bytes`.
fn freeze_at_all(bytes: usize) {
    for c in 0..cpu_count() {
        run_on(c, freeze_at_here, bytes).expect("run_on");
    }
}

/// Reactor passes on this core until `ok(core c's state)` (20 s at most); that state.
fn wait_for(c: usize, what: &str, ok: impl Fn(&LsmInfo) -> bool) -> LsmInfo {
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

/// Freezes every core's active store and waits until every frozen store is in a table.
fn flush_all() {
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
fn value(k: &[u8], round: u8) -> Vec<u8> {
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
fn parse_array(o: &[u8]) -> Option<Vec<Vec<u8>>> {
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
        let i = wait_for(c, "tables", |i| i.tables >= 2 && i.frozen == 0);
        assert!(i.stats.flushes >= 2 && i.stats.flushed_entries > 0 && i.stats.table_pages > 0, "CPU {c}: {i:?}");
        assert!(i.checkpoint.lsn > 0, "CPU {c}: {i:?}");
        assert!(!i.disk_full && !i.broken && !i.drop_tables, "CPU {c}: {i:?}");
    }
    check_all(&want, "before the restart");
    restart_all();
    let mut reads = 0;
    for c in 0..cores {
        let i = lsm_info(c);
        assert!(i.tables >= 2, "CPU {c}: tables lost in the restart: {i:?}");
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

/// Flush throughput (8 MiB of 1 KiB values per core at a 4 MiB freeze size) and recovery time (logged, not asserted).
#[test_case]
fn lsm_flush_throughput() {
    let _s = Session::start();
    freeze_at_all(4 << 20);
    let k = keys_all(8 * 1024, "lsm-rate");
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
    // Recovery: 3 tables per core and a log tail of 2 MiB per core (the second write of every key, not flushed).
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
        assert!(i.tables >= MAX_FROZEN, "CPU {c}: {i:?}");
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

fn wake_readers(c: usize) {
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
        if lsm_info(c).jobs == lsm::MAX_JOBS && info(c).stats.stalled > stalled {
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
    out2.extend(serve(&mut conn2, &mut sh2, &mut pipe2, b"", |o| o.len() + out2.len() >= 5));
    assert_eq!(out2, b"+OK\r\n");
    out.extend(serve(&mut conn, &mut sh, &mut pipe, b"", |o| o.len() + out.len() >= 8));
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
