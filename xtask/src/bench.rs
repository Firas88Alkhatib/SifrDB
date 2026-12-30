//! `cargo xtask bench` (roadmap 4.6, ADR 0007): boots the release image with the guest's Redis server forwarded to a
//! free host port (`e2e::boot`; with `--net tap` on the host tap device instead, talking to 10.0.3.2:6379 directly,
//! `e2e::boot_tap`), fills the key space, and runs `redis-benchmark` (package `redis-tools`; a missing one
//! is a clear error) over a fixed matrix (`TESTS` x `CLIENTS` x `PIPELINES`, `requests` each). Each case's CSV row
//! gives throughput and latencies; with `--repeat <n>` the matrix runs n times and each metric keeps its median.
//!
//! With `--redis-baseline`, the same matrix then runs (same `fill`, `run_matrix`) against real Redis in a Linux guest
//! of the same VM shape (`redis_guest`; prepared before the SifrDB run, so a failed download fails early).
//!
//! Writes `target/bench/latest.json` (`SCHEMA`; the `redis` section, `{"guest": ..., "cases": ...}`, is filled by
//! `--redis-baseline` and `null` otherwise), prints a table, and compares with `bench/baseline.json` if it exists: a
//! throughput drop over `MAX_RPS_DROP` or a p99 rise over `MAX_P99_RISE` is flagged. Only `--strict` turns a flag into
//! a failure: slirp (user networking) makes the figures noisy, and SYN retries on its backlog of 1 put 200/400/800 ms
//! outliers into `max`. The VM's network (`vm.net`, `vm.vhost`) and redis-benchmark's client threads
//! (`params.client_threads`, `CLIENT_THREADS`) are the setup (`Setup`): a run on another setup than the baseline's is
//! compared for information only (a note, nothing flagged), and SifrDB/Redis ratios use the baseline's Redis figures
//! only if they were measured on the same setup. When this run or the baseline has a
//! `redis` section (this run's first), SifrDB/Redis ratios per case are printed too. `--save-baseline` writes the run
//! to `bench/baseline.json` (an existing `redis` section is kept unless this run has its own). Not part of `ci`: too
//! slow and too noisy for a gate.
//!
//! **Durability** (`--wal`, recorded as `params.sifrdb_wal`). By default (`off`) SifrDB boots with its write-ahead log
//! off on the scratch disk, as Redis's default config runs without persistence: both do the same work. With `--wal on`
//! (roadmap 7.4b-ii) SifrDB acknowledges a write only once its log record is on the NVMe disk: it boots on a fresh
//! persistent image (`qemu::PersistentImage`, created per run and deleted after) in QEMU's default cache mode, so a
//! guest flush reaches the host as fdatasync (never `snapshot=on` or `cache=unsafe`, which drop flushes), with the
//! block cache at its default; the Redis guest of `--redis-baseline` then runs AOF with `appendfsync always`, its data
//! directory on a second disk of the same kind (a fresh raw image on an NVMe controller, same cache mode;
//! `redis_guest` module docs), its boot disk still `snapshot=on`. The bench checks what Redis really runs (`INFO
//! persistence`, `CONFIG GET appendfsync`) and records it in the `redis` section's `persistence` (`aof-always`, or
//! `none` without persistence; a section without the field ran without). A wal-on run writes
//! `target/bench/latest-wal.json` and compares with `bench/baseline-wal.json` (`--save-baseline` writes that), a
//! wal-off one keeps `latest.json` and `baseline.json`: same schema, and a run is never compared with a baseline of the
//! other mode, nor are ratios taken (or a `redis` section kept on save) between a durable SifrDB run and a Redis section
//! without persistence, or the reverse. Durable SETs wait for host fdatasyncs (about 2.6 ms each on the dev machine),
//! so a wal-on run gives its cases other request counts (`requests`). Wal on,
//! the guest's serial lines give the run's flush and compaction commits (`lsm_activity`), and its quiet-period reports
//! each case's storage figures (roadmap 7.5a, `bench_guest`: log batches, records per batch, write and flush time per
//! batch, reply waits, table reads, block cache hits and misses): stored as the case's `guest` object in
//! `latest-wal.json` (`compare` ignores it, so a baseline without it compares the same) and printed as a second table.
//! Waiting for the report after each fill and case (about 0.6 s) replaces `CASE_PAUSE`.
//!
//! **Table reads.** After the matrix's own cases, two GET cases (`TABLE_CASES`) read random keys of a larger key space
//! (`TABLE_KEYSPACE`, 500k keys of 64 B), the part beyond `KEYSPACE` filled right before them (12 pipelined
//! connections, `fill`). Wal on, every core holds about 1.25 memtables of them, so each flushes during the fill, and
//! the `DBSIZE` that ends the fill freezes the rest (a merge scan freezes the active stores): nearly every GET goes to
//! the tables and, as a core's tables (about 11 MiB) fit its 64 MiB block cache, to the cache once read (the
//! throughput case runs first and warms it for the latency case). Wal off there are no tables: the same keys stay in
//! memory (within `kv::MEMORY_CAP`, 24 MiB per core, which rules out a larger space), so the contrast shows the table
//! path's cost. The cases' keys name the space (`GET c1 P1 500k keys`). Each round of `--repeat` starts with a
//! FLUSHALL and fills both spaces again (`fill_plan`).
//!
//! A wal-on run takes about 3-3.5 min for SifrDB on KVM (of which 75-85 s are the fills: about 6-7k durable SETs per
//! second over 12 connections), then about 2 min for Redis; wal off, about 2.5 min for SifrDB.

use std::{
    collections::BTreeMap,
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    Profile, Result, bench_guest, e2e, image,
    output::Log,
    qemu::{self, Net, QemuOptions},
    redis, redis_guest,
};

/// What `cargo xtask bench` was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BenchOptions {
    /// How long to wait for the guest's servers to listen.
    pub boot_timeout: Duration,
    /// Runs of the whole matrix; each metric keeps its median.
    pub repeat: usize,
    /// Exit nonzero if the comparison with the baseline flags a regression.
    pub strict: bool,
    /// Copy the run to `bench/baseline.json`.
    pub save_baseline: bool,
    /// Also run the matrix against Redis in a Linux guest (`redis_guest`), as the `redis` section.
    pub redis_baseline: bool,
    /// The guests' network (both guests use the same).
    pub net: Net,
    /// SifrDB's durability switch (module docs, "Durability"); `Off` unless `--wal on`.
    pub wal: qemu::Wal,
}

/// Version of `latest.json`'s layout; a baseline of another version is not compared.
pub const SCHEMA: u64 = 1;
/// The benchmark client.
const REDIS_BENCHMARK: &str = "redis-benchmark";
/// redis-benchmark's test names (`-t`, lower case) as its CSV prints them.
const TESTS: [&str; 3] = ["PING_MBULK", "SET", "GET"];
/// Concurrent connections. The guest's Redis server has 16 sockets (`KV_SOCKETS`, a unit test checks): more clients
/// than that are refused (reset), and redis-benchmark's first connection (its CONFIG probe) and the previous case's
/// closing connections take sockets too, so the largest case leaves 4 free. 50 clients wait for more sockets.
const CLIENTS: [usize; 3] = [1, 8, 12];
/// redis-benchmark's client threads (`--threads`): with one, the client itself is the limit at 12 clients (one host
/// core at 100 %), for SifrDB and Redis alike. The same for both guests; recorded as `params.client_threads` (and the
/// `redis` section's `client_threads`), a document without it ran with one.
const CLIENT_THREADS: u64 = 4;
/// Requests per round trip (`-P`).
const PIPELINES: [usize; 2] = [1, 16];
/// Value size in bytes (`-d`): a small cache-style value, as in most Redis benchmarks; the per-request cost is then the
/// network and the command path, not copying.
const VALUE_SIZE: usize = 64;
/// Keys (`-r`: redis-benchmark draws `key:<12-digit n>`, n < KEYSPACE). Filled before the matrix (`fill`), so GET
/// always hits.
const KEYSPACE: usize = 100_000;
/// The table-read cases (module docs, "Table reads"): GET with these `(clients, pipeline)`, run last: throughput-bound
/// first (its 2.4M reads warm the block cache), then latency-bound.
const TABLE_CASES: [(usize, usize); 2] = [(12, 16), (1, 1)];
/// SETs per pipelined exchange of `fill`, per connection.
const FILL_BATCH: usize = 25_000;
/// `fill`'s connections, each SETting its own share of the keys at once: with the WAL on, one pipelined connection
/// fills at a few thousand SETs per second (its requests per group commit are bounded), several share each commit.
/// Within the server's sockets (`KV_SOCKETS`, with `fill`'s own connection for FLUSHALL and DBSIZE).
const FILL_CONNECTIONS: usize = 12;
/// A case that fails (a connection the guest refused while its sockets were still closing) is run again, this often
/// in total.
const ATTEMPTS: usize = 3;
/// Pause between cases, so the previous case's connections are closed in the guest before the next connects.
const CASE_PAUSE: Duration = Duration::from_millis(500);
/// Pause before running a failed case again.
const RETRY_PAUSE: Duration = Duration::from_secs(2);
/// One redis-benchmark run is ended after this long (a stalled server).
const CASE_TIMEOUT: Duration = Duration::from_secs(120);
/// QEMU's lifetime per run of the matrix (about 80 s for SifrDB on KVM, 150 s for Redis; this covers retries and
/// slow hosts).
const MATRIX_BUDGET: Duration = Duration::from_secs(900);
/// A case's throughput below the baseline's by more than this fraction is flagged.
pub const MAX_RPS_DROP: f64 = 0.10;
/// A case's p99 latency above the baseline's by more than this fraction is flagged.
pub const MAX_P99_RISE: f64 = 0.20;

/// The key space of the table-read cases (module docs, "Table reads"): past a memtable on every core with the WAL on
/// (about 125k keys of `VALUE_SIZE` per core, charged about 170 B each: 1.25 times the 16 MiB freeze size), and within
/// the stores' memory cap without it (24 MiB per core).
pub const TABLE_KEYSPACE: usize = 500_000;

/// One cell of the matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    pub test: &'static str,
    pub clients: usize,
    pub pipeline: usize,
    /// The key space it draws from (`-r`), filled before it runs.
    pub keys: usize,
    /// Requests (`-n`, `requests`).
    pub requests: usize,
}

impl Case {
    /// Its key in the JSON sections, e.g. `SET c8 P16`, or `GET c1 P1 2000k keys` outside `KEYSPACE`.
    pub fn key(&self) -> String {
        let base = format!("{} c{} P{}", self.test, self.clients, self.pipeline);
        if self.keys == KEYSPACE { base } else { format!("{base} {}k keys", self.keys / 1000) }
    }
}

/// Requests (`-n`) of a case, sized from the tap figures with `CLIENT_THREADS` so each SifrDB case runs about 4 s
/// (Redis's slower ones longer). With `--threads`, redis-benchmark ends a run at its next 250 ms throughput tick, so the
/// elapsed time it divides by is rounded up to 250 ms: about 1.5 s cases understated throughput by up to 15 % (0.5 s
/// ones by up to 50 %); 4 s keeps that bias under about 6 %. The whole matrix takes about 80 s. With the WAL on (first
/// run, KVM): durable SETs wait for host fdatasyncs (SifrDB 300-5100 per second, Redis with AOF always 250-16000), so
/// they get far fewer, sized for about 4 s on SifrDB's P1 cases and on Redis's P16 ones (SifrDB's take 7-10 s); GETs
/// ran at 0.5-1x their wal-off rate there and get half, to keep the run near 3 minutes (2.5-7 s each); PING, which
/// touches no storage, keeps its count.
pub fn requests(test: &str, clients: usize, pipeline: usize, wal: qemu::Wal) -> usize {
    let durable_set = wal == qemu::Wal::On && test == "SET";
    let n = match (durable_set, clients, pipeline) {
        (false, 1, 1) => 20_000,
        (false, _, 1) => 15_000 * clients,
        (false, 1, _) => 300_000,
        (false, _, _) => 200_000 * clients,
        (true, 1, 1) => 1_000,
        (true, _, 1) => 300 * clients,
        (true, 1, _) => 12_000,
        (true, _, _) => 4_000 * clients,
    };
    if wal == qemu::Wal::On && test == "GET" { n / 2 } else { n }
}

/// Every case of a run with SifrDB's WAL `wal`, in the order run and printed: `TESTS` x `CLIENTS` x `PIPELINES` over
/// `KEYSPACE`, then the table-read cases (`TABLE_CASES` over `TABLE_KEYSPACE`).
pub fn matrix(wal: qemu::Wal) -> Vec<Case> {
    let mut cases = Vec::new();
    for pipeline in PIPELINES {
        for clients in CLIENTS {
            for test in TESTS {
                let requests = requests(test, clients, pipeline, wal);
                cases.push(Case { test, clients, pipeline, keys: KEYSPACE, requests });
            }
        }
    }
    for (clients, pipeline) in TABLE_CASES {
        let requests = requests("GET", clients, pipeline, wal);
        cases.push(Case { test: "GET", clients, pipeline, keys: TABLE_KEYSPACE, requests });
    }
    cases
}

/// One case's figures (latencies in milliseconds, as redis-benchmark prints them).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Metrics {
    pub rps: f64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// The JSON field names of `Metrics`, in order.
const FIELDS: [&str; 6] = ["rps", "avg_ms", "p50_ms", "p95_ms", "p99_ms", "max_ms"];

impl Metrics {
    fn values(&self) -> [f64; 6] {
        [self.rps, self.avg_ms, self.p50_ms, self.p95_ms, self.p99_ms, self.max_ms]
    }

    fn from_values(v: [f64; 6]) -> Metrics {
        Metrics { rps: v[0], avg_ms: v[1], p50_ms: v[2], p95_ms: v[3], p99_ms: v[4], max_ms: v[5] }
    }

    fn to_json(self, requests: usize) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("requests".to_owned(), json!(requests));
        for (name, v) in FIELDS.iter().zip(self.values()) {
            map.insert((*name).to_owned(), json!(v));
        }
        Value::Object(map)
    }

    fn from_json(v: &Value) -> std::result::Result<Metrics, String> {
        let mut out = [0.0; 6];
        for (slot, name) in out.iter_mut().zip(FIELDS) {
            *slot = v.get(name).and_then(Value::as_f64).ok_or_else(|| format!("no number `{name}`"))?;
        }
        Ok(Metrics::from_values(out))
    }

    /// The median of each metric over `runs` (not empty), separately.
    pub fn median(runs: &[Metrics]) -> Metrics {
        let mut out = [0.0; 6];
        for (i, slot) in out.iter_mut().enumerate() {
            let mut v: Vec<f64> = runs.iter().map(|m| m.values()[i]).collect();
            v.sort_by(f64::total_cmp);
            let mid = v.len() / 2;
            *slot = if v.len() % 2 == 1 { v[mid] } else { (v[mid - 1] + v[mid]) / 2.0 };
        }
        Metrics::from_values(out)
    }
}

/// One data row of redis-benchmark's CSV.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub test: String,
    pub metrics: Metrics,
}

/// The CSV columns used (redis-benchmark 8.0: `test,rps,avg_latency_ms,min_latency_ms,p50_latency_ms,p95_latency_ms,
/// p99_latency_ms,max_latency_ms`), found by name in the header.
const COLUMNS: [&str; 7] =
    ["test", "rps", "avg_latency_ms", "p50_latency_ms", "p95_latency_ms", "p99_latency_ms", "max_latency_ms"];

/// Splits one CSV line into fields: quoted (`"a"`, `""` inside is a quote) or bare; `None` if a quote is unbalanced.
fn csv_fields(line: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut chars = line.trim_end_matches('\r').chars().peekable();
    loop {
        let mut field = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next()? {
                    '"' if chars.peek() == Some(&'"') => {
                        chars.next();
                        field.push('"');
                    }
                    '"' => break,
                    c => field.push(c),
                }
            }
            match chars.next() {
                None => {
                    fields.push(field);
                    return Some(fields);
                }
                Some(',') => {}
                Some(_) => return None,
            }
        } else {
            loop {
                match chars.next() {
                    None => {
                        fields.push(field);
                        return Some(fields);
                    }
                    Some(',') => break,
                    Some('"') => return None,
                    Some(c) => field.push(c),
                }
            }
        }
        fields.push(field);
    }
}

/// Parses redis-benchmark's `--csv` output: a header row (its first field `test`) naming the columns, then data rows.
/// Lines before the header (warnings) and lines without the header's field count (errors, progress) are skipped; a
/// missing header or column, or a figure that is not a number, is an error.
pub fn parse_csv(text: &str) -> std::result::Result<Vec<Row>, String> {
    let mut columns: Option<[usize; 7]> = None;
    let mut width = 0;
    let mut rows = Vec::new();
    for line in text.lines() {
        let Some(fields) = csv_fields(line) else { continue };
        let Some(cols) = columns else {
            if fields.first().map(String::as_str) == Some("test") {
                let mut cols = [0; 7];
                for (slot, name) in cols.iter_mut().zip(COLUMNS) {
                    *slot = fields
                        .iter()
                        .position(|f| f == name)
                        .ok_or_else(|| format!("redis-benchmark's CSV header has no `{name}` column: {line:?}"))?;
                }
                columns = Some(cols);
                width = fields.len();
            }
            continue;
        };
        if fields.len() != width || fields[0] == "test" {
            continue;
        }
        let mut v = [0.0; 6];
        for (slot, (&col, name)) in v.iter_mut().zip(cols[1..].iter().zip(&COLUMNS[1..])) {
            *slot = fields[col]
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| format!("`{name}` is not a number in {line:?}"))?;
        }
        rows.push(Row { test: fields[cols[0]].clone(), metrics: Metrics::from_values(v) });
    }
    if columns.is_none() {
        return Err(format!("no CSV header in redis-benchmark's output: {text:?}"));
    }
    Ok(rows)
}

/// Checks once per process that `redis-benchmark` runs; its version line.
fn redis_benchmark_version() -> Result<String> {
    static CHECK: OnceLock<std::result::Result<String, String>> = OnceLock::new();
    CHECK
        .get_or_init(|| match Command::new(REDIS_BENCHMARK).arg("--version").output() {
            Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
            _ => Err("`redis-benchmark` not found: `cargo xtask bench` needs it; install redis-tools (e.g. \
                      Debian/Ubuntu `sudo apt install redis-tools`)"
                .to_owned()),
        })
        .clone()
        .map_err(Into::into)
}

/// Runs `cargo xtask bench` (module docs). Fails if the bench could not run or a case failed (after `ATTEMPTS`; the
/// others still run and are reported); with `strict`, also on a regression.
pub fn run(opts: BenchOptions) -> Result<ExitCode> {
    let tool = redis_benchmark_version()?;
    let log = Log::Terminal;
    let guest_image = if opts.redis_baseline { Some(redis_guest::ensure_prepared()?) } else { None };
    let image = image::build_logged(&e2e::build_options(Profile::Release), &log)?;
    let tagged = e2e::Tagged::with_prefix(&log, "bench:");
    let lifetime = opts.boot_timeout + MATRIX_BUDGET * opts.repeat as u32;
    let start = Instant::now();
    // Wal on: a fresh image written for real, flushes passed on to the host (module docs); deleted when dropped.
    let durable_disk = match opts.wal {
        qemu::Wal::On => Some(qemu::PersistentImage::create()?),
        qemu::Wal::Off => None,
    };
    let base = QemuOptions {
        wal: opts.wal,
        disk: durable_disk.as_ref().map_or(qemu::NvmeDisk::Scratch, qemu::PersistentImage::disk),
        ..QemuOptions::default()
    };
    match opts.wal {
        qemu::Wal::Off => println!(
            "bench: SifrDB boots with its write-ahead log off (writes not durable), as Redis runs with persistence off"
        ),
        qemu::Wal::On => println!(
            "bench: SifrDB boots with its write-ahead log on (a write is acknowledged once on the NVMe disk, whose \
             flushes reach the host){}",
            if opts.redis_baseline { "; Redis runs AOF with appendfsync always" } else { "" }
        ),
    }
    let cases = matrix(opts.wal);
    let (service, addr) = match opts.net {
        Net::User => {
            let (service, _echo_port, port) = e2e::boot(&image, base, opts.boot_timeout, lifetime, &tagged)?;
            println!(
                "bench: Redis server up after {:.1} s, forwarded from 127.0.0.1:{port}",
                start.elapsed().as_secs_f64()
            );
            (service, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        }
        Net::Tap => {
            let service = e2e::boot_tap(&image, base, opts.boot_timeout, lifetime, &tagged, None)?;
            let addr = tap_redis_addr();
            println!("bench: Redis server up after {:.1} s at {addr} (tap)", start.elapsed().as_secs_f64());
            (service, addr)
        }
    };
    // Wal on: the guest's storage counters around every case (`bench_guest`).
    let probe = (opts.wal == qemu::Wal::On).then_some(&service);
    let measured = run_matrix(addr, opts.repeat, &cases, probe);
    let output = service.stop();
    drop(durable_disk);
    let (results, guests) = match measured {
        Ok(r) => r,
        Err(e) => {
            println!("bench: QEMU output:");
            log.block(&output);
            return Err(e);
        }
    };
    let sifrdb_secs = start.elapsed().as_secs_f64();
    if opts.wal == qemu::Wal::On {
        let (flushes, compactions) = lsm_activity(&String::from_utf8_lossy(&output));
        println!(
            "bench: SifrDB run took {sifrdb_secs:.0} s; its LSM committed {flushes} flushes and {compactions} \
             compactions (serial lines)"
        );
    } else {
        println!("bench: SifrDB run took {sifrdb_secs:.0} s");
    }
    let redis = match guest_image {
        Some(image) => Some(measure_redis(&opts, image, &cases)?),
        None => None,
    };
    let (accel, cpu) = qemu::accel_and_cpu(QemuOptions::default())?;
    let vhost = opts.net == Net::Tap && qemu::vhost_usable();
    let env = Env {
        accel,
        cpu: &cpu,
        net: opts.net,
        vhost,
        git: git_state(),
        tool: &tool,
        repeat: opts.repeat,
        wal: opts.wal,
    };
    let mut latest = document(&results, redis.as_ref().map(|(r, g)| (r.as_slice(), g)), &env);
    attach_guests(&mut latest, &cases, &guests);
    let latest_path = latest_path(opts.wal);
    write_json(&latest_path, &latest)?;
    println!("bench: wrote {}", latest_path.display());

    let baseline_path = baseline_path(opts.wal);
    let baseline = read_json(&baseline_path)?;
    let comparison = match &baseline {
        Some(b) => match compare(b, &latest) {
            Ok(c) => Some(c),
            Err(e) => {
                println!("bench: not compared with {}: {e}", baseline_path.display());
                None
            }
        },
        None => {
            println!("bench: no {} to compare with (`--save-baseline` writes it)", baseline_path.display());
            None
        }
    };
    println!("bench: SifrDB");
    print!("{}", table(&results, comparison.as_ref()));
    if opts.wal == qemu::Wal::On {
        println!("bench: SifrDB's storage per case (guest reports; totals over the cores, ms per batch / per wait)");
        let rows: Vec<(String, Option<&Value>)> =
            cases.iter().map(|c| (c.key(), latest.pointer(&format!("/sifrdb/{}/guest", c.key())))).collect();
        print!("{}", bench_guest::table(&rows));
    }
    if let Some((redis_results, guest)) = &redis {
        println!("bench: Redis {} ({})", guest.redis_version, guest.os);
        print!("{}", table(redis_results, None));
    }
    print_ratios(&latest, baseline.as_ref());
    println!("bench: done after {:.0} s", start.elapsed().as_secs_f64());
    let mut failed: Vec<String> = results.iter().filter(|(_, r)| r.is_err()).map(|(c, _)| c.key()).collect();
    if let Some((redis_results, _)) = &redis {
        failed.extend(redis_results.iter().filter(|(_, r)| r.is_err()).map(|(c, _)| format!("redis {}", c.key())));
    }
    if opts.save_baseline {
        write_json(&baseline_path, &with_kept_redis(latest, baseline.as_ref()))?;
        println!("bench: saved as {}", baseline_path.display());
    }
    let regressions = comparison.as_ref().map_or(0, Comparison::regressions);
    if regressions > 0 {
        println!(
            "bench: {regressions} case(s) beyond the limits (throughput -{:.0}%, p99 +{:.0}%){}",
            MAX_RPS_DROP * 100.0,
            MAX_P99_RISE * 100.0,
            if opts.strict { "" } else { "; not an error without --strict (the figures are noisy, slirp's most)" }
        );
    }
    if !failed.is_empty() {
        // Not noise: redis-benchmark lost a connection (the guest reset it) or saw an error, `ATTEMPTS` times.
        println!("bench: {} case(s) failed: {}", failed.len(), failed.join(", "));
    }
    Ok(if !failed.is_empty() || (opts.strict && regressions > 0) { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// Redis in the Linux guest (`redis_guest`): the same fill and matrix as SifrDB's. With the WAL on, on a data disk
/// with AOF and `appendfsync always` (module docs); what Redis really runs must match (`expected_persistence`).
fn measure_redis(
    opts: &BenchOptions,
    image: redis_guest::GuestImage,
    cases: &[Case],
) -> Result<(Vec<(Case, Outcome)>, RedisGuest)> {
    let start = Instant::now();
    let data = match opts.wal {
        qemu::Wal::On => Some(qemu::PersistentImage::create()?),
        qemu::Wal::Off => None,
    };
    let data_path = data.as_ref().map(qemu::PersistentImage::path);
    let lifetime = opts.boot_timeout + MATRIX_BUDGET * opts.repeat as u32;
    let guest = redis_guest::boot(opts.net, opts.boot_timeout, lifetime, data_path.as_deref())?;
    println!("bench: Redis guest up after {:.1} s at {}", start.elapsed().as_secs_f64(), guest.addr);
    let info = redis_guest::info(guest.addr, "server")?;
    let field = |name| redis_guest::info_field(&info, name).unwrap_or("unknown").to_owned();
    let persistence = redis_guest::persistence(guest.addr)?;
    let want = expected_persistence(opts.wal.name());
    if persistence != want {
        return Err(format!(
            "the Redis guest runs with persistence `{persistence}`, a run with the WAL {} needs `{want}` (serial log {})",
            opts.wal.name(),
            guest.log.display()
        )
        .into());
    }
    let data_disk = data.as_ref().map(|_| DATA_DISK.to_owned());
    println!(
        "bench: Redis persistence: {persistence}{}",
        data_disk.as_ref().map_or(String::new(), |d| format!(", data on a fresh {d} disk"))
    );
    let about = RedisGuest {
        redis_version: field("redis_version"),
        os: field("os"),
        image_sha512: image.sha512,
        persistence,
        data_disk,
    };
    let measured = run_matrix(guest.addr, opts.repeat, cases, None).map(|(results, _)| results);
    let output = guest.service.stop();
    drop(data);
    println!("bench: Redis run took {:.0} s", start.elapsed().as_secs_f64());
    match measured {
        Ok(results) => {
            let _ = fs::remove_file(&guest.log);
            Ok((results, about))
        }
        Err(e) => {
            println!("bench: Redis guest's QEMU output: {}", String::from_utf8_lossy(&output).trim());
            Err(format!("{e} (Redis guest; serial log {})", guest.log.display()).into())
        }
    }
}

/// What the `redis` section records about the guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedisGuest {
    pub redis_version: String,
    /// `INFO server`'s `os` (kernel name, release, machine).
    pub os: String,
    pub image_sha512: String,
    /// What Redis ran with (`redis_guest::persistence_of`: `none`, `aof-always`).
    pub persistence: String,
    /// The kind of disk its data directory was on, if it had one (`DATA_DISK`).
    pub data_disk: Option<String>,
}

/// The Redis guest's data disk (`redis_guest::data_disk_args`), as the `redis` section records it.
const DATA_DISK: &str = "nvme";

/// The run's and the baseline's file names for SifrDB's WAL `wal` (module docs, "Durability").
pub fn file_names(wal: qemu::Wal) -> (&'static str, &'static str) {
    match wal {
        qemu::Wal::Off => ("latest.json", "baseline.json"),
        qemu::Wal::On => ("latest-wal.json", "baseline-wal.json"),
    }
}

/// `target/bench/latest[-wal].json`.
fn latest_path(wal: qemu::Wal) -> PathBuf {
    crate::target_dir().join("bench").join(file_names(wal).0)
}

/// `bench/baseline[-wal].json` in the workspace.
fn baseline_path(wal: qemu::Wal) -> PathBuf {
    crate::workspace_root().join("bench").join(file_names(wal).1)
}

/// The guest's Redis server on the tap device.
pub fn tap_redis_addr() -> SocketAddr {
    let ip: Ipv4Addr = Net::Tap.guest_ip().parse().unwrap_or_else(|e| unreachable!("TAP_GUEST_IP: {e}"));
    SocketAddr::from((ip, qemu::GUEST_REDIS_PORT))
}

/// SETs the keys `range` of what redis-benchmark draws (`key:%012d`, `VALUE_SIZE` bytes), over `FILL_CONNECTIONS`
/// pipelined connections at once (`fill_shares`), `FILL_BATCH` per exchange, after a FLUSHALL if the range starts at
/// 0 (else the keys below it are there, `fill_plan`), then checks that `DBSIZE` is its end.
/// Every connection is proven by a PING first (`connect_served`): the guest resets one that lands while the previous
/// case's sockets are still closing.
fn fill(addr: SocketAddr, range: std::ops::Range<usize>) -> Result<()> {
    let start = Instant::now();
    let keys = range.end;
    let mut s = redis::connect_served(addr)?.0;
    let err = |e: String| format!("bench: filling keys {range:?}: {e}");
    if range.start == 0 {
        let got = redis::exchange(&mut s, &redis::resp(&[b"FLUSHALL"]), 5).map_err(err)?;
        if got != b"+OK\r\n" {
            return Err(err(format!("FLUSHALL: {:?}", String::from_utf8_lossy(&got))).into());
        }
    }
    let filled: Vec<std::result::Result<(), String>> = thread::scope(|scope| {
        let workers: Vec<_> =
            fill_shares(range.clone()).into_iter().map(|share| scope.spawn(move || fill_share(addr, share))).collect();
        workers.into_iter().map(|w| w.join().unwrap_or_else(|_| Err("a fill thread panicked".to_owned()))).collect()
    });
    if let Some(e) = filled.into_iter().find_map(std::result::Result::err) {
        return Err(err(e).into());
    }
    let want = format!(":{keys}\r\n");
    let got = redis::exchange(&mut s, &redis::resp(&[b"DBSIZE"]), want.len()).map_err(err)?;
    if got != want.as_bytes() {
        return Err(err(format!("DBSIZE {:?}, expected {want:?}", String::from_utf8_lossy(&got))).into());
    }
    println!("bench: filled keys {range:?} in {:.1} s", start.elapsed().as_secs_f64());
    Ok(())
}

/// The key ranges `fill`'s connections SET: `range` cut into at most `FILL_CONNECTIONS` contiguous, non-empty ranges
/// of nearly equal size.
pub fn fill_shares(range: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
    let len = range.len();
    let n = FILL_CONNECTIONS.min(len);
    (0..n).map(|i| range.start + len * i / n..range.start + len * (i + 1) / n).collect()
}

/// One connection's share of `fill`: SETs of the keys in `share`, `FILL_BATCH` per pipelined exchange, each reply
/// checked.
fn fill_share(addr: SocketAddr, share: std::ops::Range<usize>) -> std::result::Result<(), String> {
    let mut s = redis::connect_served(addr)?.0;
    let value = vec![b'x'; VALUE_SIZE];
    for from in share.clone().step_by(FILL_BATCH) {
        let n = FILL_BATCH.min(share.end - from);
        let mut input = Vec::with_capacity(n * (40 + VALUE_SIZE));
        for i in from..from + n {
            input.extend(redis::resp(&[b"SET", format!("key:{i:012}").as_bytes(), &value]));
        }
        let got = redis::exchange(&mut s, &input, 5 * n)?;
        if let Some(bad) = got.chunks(5).position(|r| r != b"+OK\r\n") {
            let at = bad * 5;
            return Err(format!(
                "unexpected reply to SET key:{:012}: {:?}",
                from + bad,
                String::from_utf8_lossy(&got[at..(at + 40).min(got.len())])
            ));
        }
    }
    Ok(())
}

/// The fills before each case of one round of `cases` (`fill`): `Some(keys)` where a fill comes first. The round
/// starts with a FLUSHALL and `0..KEYSPACE`; a case over a larger space first fills the part of it not filled yet (the
/// spaces are prefixes of one another, `key:0..n`, and the cases before only overwrote keys in theirs with values of
/// the same size).
pub fn fill_plan(cases: &[Case]) -> Vec<Option<std::ops::Range<usize>>> {
    let mut filled = 0;
    cases
        .iter()
        .map(|case| {
            let keys = case.keys.max(KEYSPACE);
            let from = filled;
            (keys > filled || filled == 0).then(|| {
                filled = keys;
                from..keys
            })
        })
        .collect()
}

/// The commits of flushes and compactions in the guest's serial output (`kernel/src/kv/lsm.rs`'s `info!` lines).
pub fn lsm_activity(serial: &str) -> (usize, usize) {
    let commits = |what: &str| serial.lines().filter(|l| l.contains(what) && l.trim_end().ends_with("commits")).count();
    (commits(": flush of table "), commits(": compaction of L"))
}

/// A case's figures, or why it failed.
pub type Outcome = std::result::Result<Metrics, String>;

/// `run_matrix`'s results: each case's figures, and its guest storage figures (`None` without them).
type Measured = (Vec<(Case, Outcome)>, Vec<Option<Value>>);

/// The matrix `repeat` times, each round filled as `fill_plan` says; each case's median figures (or its failure, if
/// any run of it failed), in `cases` order. A failed case does not stop the others; a failed fill does. With `probe`
/// (SifrDB with the WAL on), also each case's guest storage figures (`bench_guest`; the last round's; `None` where a
/// report did not come): the guest's report set is awaited after every fill and every case, and a case's figures are
/// the difference between the set after it and the one before; that wait replaces `CASE_PAUSE` (the guest reports only
/// once it is quiet, the previous case's connections closed).
fn run_matrix(addr: SocketAddr, repeat: usize, cases: &[Case], probe: Option<&qemu::Service>) -> Result<Measured> {
    let plan = fill_plan(cases);
    let mut runs: Vec<Vec<Outcome>> = vec![Vec::with_capacity(repeat); cases.len()];
    let mut guests: Vec<Option<Value>> = vec![None; cases.len()];
    let report_after = |from: usize| probe.and_then(|p| bench_guest::wait_report(p, from));
    let output_len = || probe.map_or(0, |p| p.output().len());
    let start = Instant::now();
    // The report set that closed the previous step (a fill or a case).
    let mut last: Option<bench_guest::Report> = None;
    for round in 1..=repeat {
        for (((case, results), guest), fill_first) in cases.iter().zip(&mut runs).zip(&mut guests).zip(&plan) {
            if let Some(range) = fill_first {
                fill(addr, range.clone())?;
                if probe.is_some() {
                    last = report_after(output_len());
                }
            }
            if last.is_none() {
                thread::sleep(CASE_PAUSE);
            }
            let case_start = Instant::now();
            let outcome = run_case(addr, case)?;
            if probe.is_some() {
                let after = report_after(output_len());
                *guest = match (&last, &after) {
                    (Some(before), Some(after)) => Some(bench_guest::guest_json(&bench_guest::deltas(before, after))),
                    _ => {
                        println!("bench: {}: no guest report around it", case.key());
                        None
                    }
                };
                last = after;
            }
            match &outcome {
                Ok(m) => println!(
                    "bench: {}: {:.0} rps, p99 {:.3} ms ({:.1} s)",
                    case.key(),
                    m.rps,
                    m.p99_ms,
                    case_start.elapsed().as_secs_f64()
                ),
                Err(e) => println!("bench: {}: {e}", case.key()),
            }
            results.push(outcome);
        }
        println!("bench: run {round} of {repeat} done after {:.1} s", start.elapsed().as_secs_f64());
    }
    Ok((cases.iter().copied().zip(runs).map(|(case, r)| (case, combine(r))).collect(), guests))
}

/// Puts each case's guest figures (`run_matrix`) into its entry of the `sifrdb` section as `guest`. `compare` reads
/// only the `Metrics` fields, so a baseline without them compares the same.
fn attach_guests(doc: &mut Value, cases: &[Case], guests: &[Option<Value>]) {
    for (case, guest) in cases.iter().zip(guests) {
        if let (Some(g), Some(entry)) =
            (guest, doc.pointer_mut(&format!("/sifrdb/{}", case.key())).and_then(Value::as_object_mut))
        {
            entry.insert("guest".to_owned(), g.clone());
        }
    }
}

/// One case's runs: the per-metric median, or the first failure (with how many runs failed).
fn combine(runs: Vec<Outcome>) -> Outcome {
    let total = runs.len();
    let (ok, failed): (Vec<_>, Vec<_>) = runs.into_iter().partition(Outcome::is_ok);
    match failed.into_iter().next() {
        Some(Err(e)) if total > 1 => Err(format!("{} of {total} runs failed; first: {e}", total - ok.len())),
        Some(Err(e)) => Err(e),
        _ => Ok(Metrics::median(&ok.into_iter().flatten().collect::<Vec<_>>())),
    }
}

/// One case with redis-benchmark, run again (up to `ATTEMPTS`) if it failed. `Err` only if redis-benchmark could not
/// be started.
fn run_case(addr: SocketAddr, case: &Case) -> Result<Outcome> {
    let mut last = String::new();
    for attempt in 1..=ATTEMPTS {
        if attempt > 1 {
            println!("bench: {}: attempt {attempt} after: {last}", case.key());
            thread::sleep(RETRY_PAUSE);
        }
        let mut cmd = Command::new(REDIS_BENCHMARK);
        cmd.args(["-h", &addr.ip().to_string(), "-p", &addr.port().to_string(), "--csv", "--precision", "3"])
            .args(["-t", &case.test.to_ascii_lowercase()])
            .args(["-c", &case.clients.to_string(), "-P", &case.pipeline.to_string()])
            .args(["--threads", &CLIENT_THREADS.to_string()])
            .args(["-n", &case.requests.to_string(), "-r", &case.keys.to_string(), "-d", &VALUE_SIZE.to_string()]);
        let out = qemu::bounded(&cmd, CASE_TIMEOUT)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("running {REDIS_BENCHMARK}: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        // redis-benchmark warns that it could not read CONFIG (the server has no CONFIG command): not an error.
        let errors: Vec<&str> = stderr.lines().filter(|l| !l.contains("Could not fetch server CONFIG")).collect();
        match parse_csv(&stdout).map(|rows| rows.into_iter().find(|r| r.test == case.test)) {
            Ok(Some(row)) if out.status.success() && errors.is_empty() => return Ok(Ok(row.metrics)),
            Ok(_) => last = format!("status {}, stderr {:?}", out.status, errors.join(" | ")),
            Err(e) => last = e,
        }
    }
    Ok(Err(format!("failed {ATTEMPTS} times; last: {last}")))
}

/// What the JSON records about the run besides the figures.
struct Env<'a> {
    accel: &'a str,
    cpu: &'a str,
    net: Net,
    /// The tap ran with vhost-net.
    vhost: bool,
    git: Value,
    tool: &'a str,
    repeat: usize,
    wal: qemu::Wal,
}

/// A section's cases: each case's figures, or its error.
fn cases_json(results: &[(Case, Outcome)]) -> Value {
    let mut cases = serde_json::Map::new();
    for (case, outcome) in results {
        let entry = match outcome {
            Ok(m) => m.to_json(case.requests),
            Err(e) => json!({ "requests": case.requests, "error": e }),
        };
        cases.insert(case.key(), entry);
    }
    Value::Object(cases)
}

/// `latest.json`'s content; `redis`: the Redis guest's results, if measured.
fn document(results: &[(Case, Outcome)], redis: Option<(&[(Case, Outcome)], &RedisGuest)>, env: &Env) -> Value {
    let vm = json!({
        "smp": qemu::VM_SMP,
        "mem": qemu::VM_MEM,
        "accel": env.accel,
        "cpu": env.cpu,
        "net": env.net.name(),
        "vhost": env.vhost,
    });
    let redis = redis.map_or(Value::Null, |(results, guest)| {
        json!({
            "guest": {
                "image": redis_guest::IMAGE_NAME,
                "image_sha512": guest.image_sha512,
                "redis_version": guest.redis_version,
                "os": guest.os,
                "vm": vm,
                "data_disk": guest.data_disk,
            },
            "persistence": guest.persistence,
            "client_threads": CLIENT_THREADS,
            "cases": cases_json(results),
        })
    });
    json!({
        "schema": SCHEMA,
        "vm": vm,
        "git": env.git,
        "tool": env.tool,
        "params": {
            "value_size": VALUE_SIZE,
            "keyspace": KEYSPACE,
            "table_keyspace": TABLE_KEYSPACE,
            "repeat": env.repeat,
            "client_threads": CLIENT_THREADS,
            "sifrdb_wal": env.wal.name(),
        },
        "sifrdb": cases_json(results),
        "redis": redis,
    })
}

/// `{"commit": <HEAD>, "dirty": <uncommitted changes>}`; nulls if git is not usable.
fn git_state() -> Value {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(crate::workspace_root())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    json!({
        "commit": git(&["rev-parse", "HEAD"]),
        "dirty": git(&["status", "--porcelain"]).map(|s| !s.is_empty()),
    })
}

/// `latest` to be saved as the baseline: its `redis` section if it has one, else the old baseline's.
fn with_kept_redis(mut latest: Value, old: Option<&Value>) -> Value {
    // Only Redis figures from this run's setup and durability: a baseline's ratios must compare like with like.
    let kept = old
        .and_then(|b| b.get("redis"))
        .filter(|r| !r.is_null() && redis_setup(r) == setup(&latest) && persistence_mismatch(&latest, r).is_none());
    if let (Some(redis), Some(obj)) = (kept, latest.as_object_mut())
        && obj.get("redis").is_none_or(Value::is_null)
    {
        obj.insert("redis".to_owned(), redis.clone());
    }
    latest
}

fn write_json(path: &Path, v: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(v).map_err(|e| format!("encoding {}: {e}", path.display()))?;
    fs::write(path, text + "\n").map_err(|e| format!("writing {}: {e}", path.display()).into())
}

/// The JSON at `path`, `None` if there is no file.
fn read_json(path: &Path) -> Result<Option<Value>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display()).into()),
    }
}

/// A case's change against the baseline.
#[derive(Clone, Debug, PartialEq)]
pub struct Delta {
    /// Relative throughput change (-0.15: 15% fewer requests per second).
    pub rps: f64,
    /// Relative p99 change (+0.25: 25% slower).
    pub p99: f64,
}

impl Delta {
    pub fn regressed(&self) -> bool {
        self.rps < -MAX_RPS_DROP || self.p99 > MAX_P99_RISE
    }
}

/// `latest`'s `sifrdb` section against the baseline's, per case.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Comparison {
    pub deltas: BTreeMap<String, Delta>,
    /// Cases in the baseline that this run lacks (the matrix changed).
    pub missing: Vec<String>,
    /// Cases with figures in the baseline that failed in this run (counted as regressions).
    pub failed: Vec<String>,
    /// Differences in the VM (accelerator, CPU, network) that make the comparison weak.
    pub notes: Vec<String>,
    /// The baseline ran on another setup (`setup`: network, client threads): the deltas are shown for information,
    /// nothing is flagged.
    pub other_setup: bool,
}

impl Comparison {
    pub fn regressions(&self) -> usize {
        if self.other_setup {
            return 0;
        }
        self.deltas.values().filter(|d| d.regressed()).count() + self.failed.len()
    }
}

/// What makes two runs comparable besides the VM shape: the guests' network and the benchmark client's threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup<'a> {
    pub net: &'a str,
    pub vhost: bool,
    pub client_threads: u64,
}

impl std::fmt::Display for Setup<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "net {}, vhost {}, {} client threads", self.net, self.vhost, self.client_threads)
    }
}

/// A document's setup: `vm.net`, `vm.vhost` and `params.client_threads` (a baseline from before they existed ran on
/// slirp, with one client thread).
pub fn setup(doc: &Value) -> Setup<'_> {
    vm_setup(doc.get("vm"), doc.pointer("/params/client_threads"))
}

/// The setup a `redis` section was measured on: its `guest.vm.net`, `guest.vm.vhost` and `client_threads` (a section
/// from before they existed ran on slirp, with one client thread).
pub fn redis_setup(redis: &Value) -> Setup<'_> {
    vm_setup(redis.pointer("/guest/vm"), redis.get("client_threads"))
}

fn vm_setup<'a>(vm: Option<&'a Value>, threads: Option<&Value>) -> Setup<'a> {
    Setup {
        net: vm.and_then(|v| v.get("net")).and_then(Value::as_str).unwrap_or("user"),
        vhost: vm.and_then(|v| v.get("vhost")).and_then(Value::as_bool).unwrap_or(false),
        client_threads: threads.and_then(Value::as_u64).unwrap_or(1),
    }
}

/// A JSON section's cases (`name`: a path such as `sifrdb` or `redis/cases`): figures, or `None` for a case that
/// failed (it has an `error`).
fn section(doc: &Value, name: &str) -> std::result::Result<BTreeMap<String, Option<Metrics>>, String> {
    let obj =
        doc.pointer(&format!("/{name}")).and_then(Value::as_object).ok_or_else(|| format!("no `{name}` section"))?;
    obj.iter()
        .map(|(k, v)| {
            if v.get("error").is_some() {
                return Ok((k.clone(), None));
            }
            Metrics::from_json(v).map(|m| (k.clone(), Some(m))).map_err(|e| format!("`{k}`: {e}"))
        })
        .collect()
}

/// SifrDB's WAL switch in a document (`params.sifrdb_wal`; a document without it ran with the WAL off).
pub fn sifrdb_wal(doc: &Value) -> &str {
    doc.pointer("/params/sifrdb_wal").and_then(Value::as_str).unwrap_or("off")
}

/// What a `redis` section's Redis ran with (`persistence`; a section without it ran without persistence).
pub fn redis_persistence(redis: &Value) -> &str {
    redis.get("persistence").and_then(Value::as_str).unwrap_or("none")
}

/// The Redis persistence that does the same work as SifrDB with its WAL `wal` (`sifrdb_wal`'s value): a write
/// acknowledged once on disk is AOF with `appendfsync always`.
pub fn expected_persistence(wal: &str) -> &'static str {
    if wal == "on" { "aof-always" } else { "none" }
}

/// Why `redis` (a `redis` section) cannot give ratios for `latest`'s SifrDB figures: one durable, the other not.
pub fn persistence_mismatch(latest: &Value, redis: &Value) -> Option<String> {
    let (wal, persistence) = (sifrdb_wal(latest), redis_persistence(redis));
    (persistence != expected_persistence(wal)).then(|| {
        format!(
            "SifrDB ran with its WAL {wal}, the Redis figures with persistence `{persistence}` (needs `{}`)",
            expected_persistence(wal)
        )
    })
}

/// Compares the `sifrdb` sections; an error if the baseline has another schema, ran with the other WAL mode, or is
/// malformed.
pub fn compare(baseline: &Value, latest: &Value) -> std::result::Result<Comparison, String> {
    let schema = baseline.get("schema").and_then(Value::as_u64);
    if schema != Some(SCHEMA) {
        return Err(format!("its schema is {schema:?}, this xtask writes {SCHEMA}"));
    }
    let (old_wal, new_wal) = (sifrdb_wal(baseline), sifrdb_wal(latest));
    if old_wal != new_wal {
        return Err(format!("it ran with SifrDB's WAL {old_wal}, this run with it {new_wal}"));
    }
    let old = section(baseline, "sifrdb")?;
    let new = section(latest, "sifrdb")?;
    let mut c = Comparison::default();
    for (key, b) in &old {
        // A case that failed in the baseline has nothing to compare with.
        let Some(b) = b else { continue };
        let n = match new.get(key) {
            None => {
                c.missing.push(key.clone());
                continue;
            }
            Some(None) => {
                c.failed.push(key.clone());
                continue;
            }
            Some(Some(n)) => n,
        };
        let rel = |new: f64, old: f64| if old > 0.0 { new / old - 1.0 } else { 0.0 };
        c.deltas.insert(key.clone(), Delta { rps: rel(n.rps, b.rps), p99: rel(n.p99_ms, b.p99_ms) });
    }
    for field in ["accel", "cpu"] {
        let (b, n) = (baseline.pointer(&format!("/vm/{field}")), latest.pointer(&format!("/vm/{field}")));
        if b != n {
            c.notes.push(format!("the baseline's VM {field} is {b:?}, this run's {n:?}"));
        }
    }
    let (old_setup, new_setup) = (setup(baseline), setup(latest));
    if old_setup != new_setup {
        c.other_setup = true;
        c.notes.push(format!(
            "the baseline ran on another setup ({old_setup}; this run: {new_setup}), so no case is flagged; save a \
             baseline on this setup to compare"
        ));
    }
    Ok(c)
}

/// SifrDB's figures over Redis's for one case (above 1: SifrDB has more throughput, or a longer p99).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ratio {
    pub sifrdb_rps: f64,
    pub redis_rps: f64,
    pub sifrdb_p99: f64,
    pub redis_p99: f64,
}

impl Ratio {
    pub fn rps(&self) -> f64 {
        self.sifrdb_rps / self.redis_rps
    }

    pub fn p99(&self) -> f64 {
        self.sifrdb_p99 / self.redis_p99
    }
}

/// `latest`'s SifrDB figures against the Redis figures of `redis_doc` (`latest` itself or the baseline), for every
/// case both have figures for (positive throughput and p99 on the Redis side), in `matrix()` order of the keys. An
/// error if one side was durable and the other not (`persistence_mismatch`).
pub fn ratios(latest: &Value, redis_doc: &Value) -> std::result::Result<BTreeMap<String, Ratio>, String> {
    if let Some(why) = redis_doc.get("redis").and_then(|r| persistence_mismatch(latest, r)) {
        return Err(why);
    }
    let sifrdb = section(latest, "sifrdb")?;
    let redis = section(redis_doc, "redis/cases")?;
    let mut out = BTreeMap::new();
    for (key, s) in sifrdb {
        if let (Some(s), Some(Some(r))) = (s, redis.get(&key))
            && r.rps > 0.0
            && r.p99_ms > 0.0
        {
            out.insert(key, Ratio { sifrdb_rps: s.rps, redis_rps: r.rps, sifrdb_p99: s.p99_ms, redis_p99: r.p99_ms });
        }
    }
    Ok(out)
}

/// The document whose `redis` section the ratios use: `latest`'s if it has one, else the baseline's (if it has one
/// with the same schema, measured on this run's setup, `redis_setup`, with the persistence this run's WAL mode needs,
/// `persistence_mismatch`); with a name for the header.
fn redis_source<'a>(latest: &'a Value, baseline: Option<&'a Value>) -> Option<(&'a Value, &'static str)> {
    let has = |d: &Value| d.get("redis").is_some_and(|r| !r.is_null());
    if has(latest) {
        return Some((latest, "this run"));
    }
    baseline
        .filter(|b| has(b) && b.get("schema").and_then(Value::as_u64) == Some(SCHEMA))
        .filter(|b| {
            b.get("redis").is_some_and(|r| redis_setup(r) == setup(latest) && persistence_mismatch(latest, r).is_none())
        })
        .map(|b| (b, "the baseline"))
}

/// The SifrDB/Redis ratio table, if a `redis` section is at hand (`redis_source`).
fn print_ratios(latest: &Value, baseline: Option<&Value>) {
    let Some((doc, from)) = redis_source(latest, baseline) else {
        if let Some(redis) = baseline.and_then(|b| b.get("redis")).filter(|r| !r.is_null()) {
            if redis_setup(redis) != setup(latest) {
                println!(
                    "bench: no SifrDB/Redis ratios: the baseline's Redis figures are from another setup ({}); \
                     `--redis-baseline` measures Redis on this one",
                    redis_setup(redis)
                );
            } else if let Some(why) = persistence_mismatch(latest, redis) {
                println!("bench: no SifrDB/Redis ratios: {why}");
            }
        }
        return;
    };
    match ratios(latest, doc) {
        Ok(r) => {
            let version = doc.pointer("/redis/guest/redis_version").and_then(Value::as_str).unwrap_or("?");
            let persistence = doc.get("redis").map_or("none", redis_persistence);
            println!("bench: SifrDB / Redis {version}, persistence {persistence} (Redis figures from {from})");
            let wal = if sifrdb_wal(latest) == "on" { qemu::Wal::On } else { qemu::Wal::Off };
            print!("{}", ratio_table(&matrix(wal), &r));
        }
        Err(e) => println!("bench: no SifrDB/Redis ratios: {e}"),
    }
}

/// The ratios as a table, in `cases` order; cases without a ratio are left out.
fn ratio_table(cases: &[Case], ratios: &BTreeMap<String, Ratio>) -> String {
    let mut s = format!(
        "{:<22} {:>11} {:>11} {:>7} {:>10} {:>10} {:>7}\n",
        "case", "SifrDB rps", "Redis rps", "x rps", "SifrDB p99", "Redis p99", "x p99"
    );
    for case in cases {
        let Some(r) = ratios.get(&case.key()) else { continue };
        s.push_str(&format!(
            "{:<22} {:>11.0} {:>11.0} {:>7.2} {:>10.3} {:>10.3} {:>7.2}\n",
            case.key(),
            r.sifrdb_rps,
            r.redis_rps,
            r.rps(),
            r.sifrdb_p99,
            r.redis_p99,
            r.p99()
        ));
    }
    s
}

/// The results as a table, with each case's change against the baseline when compared.
fn table(results: &[(Case, Outcome)], cmp: Option<&Comparison>) -> String {
    let mut s =
        format!("{:<22} {:>11} {:>7} {:>7} {:>7} {:>7} {:>8}", "case", "rps", "avg ms", "p50", "p95", "p99", "max");
    if cmp.is_some() {
        s.push_str(&format!(" {:>8} {:>8}", "d rps", "d p99"));
    }
    s.push('\n');
    for (case, outcome) in results {
        let m = match outcome {
            Ok(m) => m,
            Err(e) => {
                s.push_str(&format!("{:<22} FAILED: {e}\n", case.key()));
                continue;
            }
        };
        s.push_str(&format!(
            "{:<22} {:>11.0} {:>7.3} {:>7.3} {:>7.3} {:>7.3} {:>8.3}",
            case.key(),
            m.rps,
            m.avg_ms,
            m.p50_ms,
            m.p95_ms,
            m.p99_ms,
            m.max_ms
        ));
        if let Some(d) = cmp.and_then(|c| c.deltas.get(&case.key())) {
            s.push_str(&format!(" {:>+7.1}% {:>+7.1}%", d.rps * 100.0, d.p99 * 100.0));
            if d.regressed() && !cmp.is_some_and(|c| c.other_setup) {
                s.push_str("  REGRESSION");
            }
        } else if cmp.is_some() {
            s.push_str("      new");
        }
        s.push('\n');
    }
    if let Some(c) = cmp {
        for key in &c.missing {
            s.push_str(&format!("{key}: in the baseline, not run\n"));
        }
        for note in &c.notes {
            s.push_str(&format!("note: {note}\n"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A case over `KEYSPACE` as a wal-off run has it.
    fn case(test: &'static str, clients: usize, pipeline: usize) -> Case {
        Case { test, clients, pipeline, keys: KEYSPACE, requests: requests(test, clients, pipeline, qemu::Wal::Off) }
    }

    /// redis-benchmark 8.0.5's output for one test, as seen against the guest (the warning is on stderr there; here it
    /// stands for junk before the header).
    const SAMPLE: &str = "WARNING: Could not fetch server CONFIG\n\
        \"test\",\"rps\",\"avg_latency_ms\",\"min_latency_ms\",\"p50_latency_ms\",\"p95_latency_ms\",\"p99_latency_ms\",\
        \"max_latency_ms\"\n\
        \"SET\",\"2714.44\",\"0.360\",\"0.232\",\"0.359\",\"0.447\",\"0.543\",\"0.839\"\n";

    #[test]
    fn parses_redis_benchmark_csv() {
        let rows = parse_csv(SAMPLE).unwrap();
        assert_eq!(
            rows,
            [Row {
                test: "SET".to_owned(),
                metrics: Metrics {
                    rps: 2714.44,
                    avg_ms: 0.36,
                    p50_ms: 0.359,
                    p95_ms: 0.447,
                    p99_ms: 0.543,
                    max_ms: 0.839
                }
            }]
        );
    }

    #[test]
    fn columns_are_found_by_name_and_quotes_are_optional() {
        // Another order, bare fields, an extra column, CRLF endings, a quoted comma and an escaped quote in the name.
        let text = "test,max_latency_ms,p99_latency_ms,p95_latency_ms,p50_latency_ms,avg_latency_ms,rps,extra\r\n\
                    \"GET, \"\"x\"\"\",9,4,3,2,1,1000,\"z\"\r\n";
        let rows = parse_csv(text).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].test, "GET, \"x\"");
        assert_eq!(
            rows[0].metrics,
            Metrics { rps: 1000.0, avg_ms: 1.0, p50_ms: 2.0, p95_ms: 3.0, p99_ms: 4.0, max_ms: 9.0 }
        );
    }

    #[test]
    fn junk_lines_are_skipped() {
        let text = format!(
            "{SAMPLE}Error: Connection reset by peer\n\"unbalanced,\"1\n\"PING_MBULK\",\"1\"\n\n{}",
            "\"GET\",\"5\",\"1\",\"0\",\"1\",\"2\",\"3\",\"4\"\n"
        );
        let rows = parse_csv(&text).unwrap();
        assert_eq!(rows.iter().map(|r| r.test.as_str()).collect::<Vec<_>>(), ["SET", "GET"]);
        // A header alone: no rows, not an error (the caller reports the missing case).
        assert_eq!(parse_csv(SAMPLE.lines().take(2).collect::<Vec<_>>().join("\n").as_str()).unwrap(), []);
    }

    #[test]
    fn a_missing_header_column_or_number_is_an_error() {
        assert!(parse_csv("").unwrap_err().contains("no CSV header"));
        assert!(parse_csv("Error: Connection reset by peer\n").unwrap_err().contains("no CSV header"));
        let no_p99 = "\"test\",\"rps\",\"avg_latency_ms\",\"p50_latency_ms\",\"p95_latency_ms\",\"max_latency_ms\"\n";
        assert!(parse_csv(no_p99).unwrap_err().contains("`p99_latency_ms`"));
        let bad = SAMPLE.replace("\"0.543\"", "\"n/a\"");
        assert!(parse_csv(&bad).unwrap_err().contains("`p99_latency_ms` is not a number"));
        let inf = SAMPLE.replace("\"2714.44\"", "\"inf\"");
        assert!(parse_csv(&inf).unwrap_err().contains("`rps` is not a number"));
    }

    #[test]
    fn csv_fields_split_quoted_and_bare() {
        assert_eq!(csv_fields("a,\"b,c\",,\"\"").unwrap(), ["a", "b,c", "", ""]);
        assert_eq!(csv_fields("").unwrap(), [""]);
        assert_eq!(csv_fields("\"x\"y"), None);
        assert_eq!(csv_fields("\"open"), None);
        assert_eq!(csv_fields("a\"b"), None);
    }

    #[test]
    fn the_median_is_per_metric() {
        let m = |rps, p99| Metrics { rps, p99_ms: p99, ..Metrics::default() };
        assert_eq!(Metrics::median(&[m(1.0, 9.0)]), m(1.0, 9.0));
        assert_eq!(Metrics::median(&[m(3.0, 1.0), m(1.0, 3.0), m(2.0, 2.0)]), m(2.0, 2.0));
        assert_eq!(Metrics::median(&[m(4.0, 1.0), m(1.0, 4.0)]), m(2.5, 2.5));
    }

    #[test]
    fn the_matrix_is_fixed_and_fits_the_server_s_sockets() {
        let cases = matrix(qemu::Wal::Off);
        assert_eq!(cases.len(), TESTS.len() * CLIENTS.len() * PIPELINES.len() + TABLE_CASES.len());
        let keys: std::collections::HashSet<String> = cases.iter().map(Case::key).collect();
        assert_eq!(keys.len(), cases.len());
        assert!(keys.contains("PING_MBULK c1 P1") && keys.contains("GET c12 P16"));
        assert!(keys.contains("GET c1 P1 500k keys") && keys.contains("GET c12 P16 500k keys"), "{keys:?}");
        for wal in [qemu::Wal::On, qemu::Wal::Off] {
            assert!(matrix(wal).iter().all(|c| c.requests >= 1000 * c.pipeline.min(4)));
        }
        let kv = std::fs::read_to_string(crate::workspace_root().join("kernel/src/kv/server.rs")).unwrap();
        let sockets: usize = kv
            .lines()
            .find_map(|l| l.strip_prefix("pub const KV_SOCKETS: usize = ")?.strip_suffix(';')?.parse().ok())
            .expect("KV_SOCKETS in kernel/src/kv/server.rs");
        // The CONFIG probe and the previous case's closing connections need sockets too.
        assert!(CLIENTS.iter().all(|&c| c + 4 <= sockets), "{CLIENTS:?} clients, {sockets} sockets");
        // `fill`'s connections and its own one for FLUSHALL and DBSIZE.
        assert!(FILL_CONNECTIONS < sockets, "{FILL_CONNECTIONS} fill connections, {sockets} sockets");
    }

    /// The wal-on matrix: the same cases over `KEYSPACE` (far fewer SET requests: each waits for a host fdatasync; half
    /// the GETs, which ran slower than wal off), and
    /// the table-read cases over `TABLE_KEYSPACE`, last.
    #[test]
    fn the_durable_matrix_has_fewer_set_requests_and_reads_a_larger_key_space() {
        let (on, off) = (matrix(qemu::Wal::On), matrix(qemu::Wal::Off));
        assert_eq!(on.len(), off.len());
        for (a, b) in on.iter().zip(&off) {
            assert_eq!((a.test, a.clients, a.pipeline), (b.test, b.clients, b.pipeline));
            if a.test == "SET" {
                assert!(a.requests * 10 <= b.requests, "{a:?} {b:?}");
                // Enough to fill a few 250 ms ticks of redis-benchmark at a few ms per group commit.
                assert!(a.requests >= 1_000, "{a:?}");
            } else if a.test == "GET" {
                assert_eq!(a.requests * 2, b.requests, "{a:?}");
            } else {
                assert_eq!(a.requests, b.requests, "{a:?}");
            }
        }
        let tables: Vec<String> = on.iter().filter(|c| c.keys != KEYSPACE).map(Case::key).collect();
        // Throughput first: it warms the block cache for the latency case.
        assert_eq!(tables, ["GET c12 P16 500k keys", "GET c1 P1 500k keys"]);
        assert!(on[on.len() - TABLE_CASES.len()..].iter().all(|c| c.keys == TABLE_KEYSPACE && c.test == "GET"));
        // Charged per key: entry overhead (57 B), key (16 B class) and value (64 B + 24 B header: 96 B class).
        let per_core = TABLE_KEYSPACE / qemu::VM_SMP as usize * (57 + 16 + 96);
        // Wal off the space fits the stores' 24 MiB caps (`kv::MEMORY_CAP`) with room for an uneven spread.
        assert!(per_core * 23 / 20 < 24 << 20, "{per_core}");
        // Wal on every core flushes at least once during the fill (a 16 MiB freeze), with room for an uneven spread.
        assert!(per_core * 17 / 20 > 16 << 20, "{per_core}");
    }

    /// Each round starts with a FLUSHALL and `KEYSPACE`; the table cases' space is filled (the rest of it) right
    /// before the first of them, and not again.
    #[test]
    fn every_round_fills_the_main_space_then_the_table_space() {
        for wal in [qemu::Wal::On, qemu::Wal::Off] {
            let cases = matrix(wal);
            let plan = fill_plan(&cases);
            let fills: Vec<(usize, std::ops::Range<usize>)> =
                plan.iter().enumerate().filter_map(|(i, f)| f.clone().map(|f| (i, f))).collect();
            let first_table = cases.len() - TABLE_CASES.len();
            assert_eq!(fills, [(0, 0..KEYSPACE), (first_table, KEYSPACE..TABLE_KEYSPACE)], "{wal:?}");
        }
        // A matrix of only large-space cases starts with its own space, flushed.
        let big = Case { keys: 300_000, ..case("GET", 1, 1) };
        assert_eq!(fill_plan(&[big, big]), [Some(0..300_000), None]);
        assert_eq!(fill_plan(&[]), []);
    }

    #[test]
    fn fill_shares_cover_the_range_once_in_near_equal_parts() {
        for range in [0..1, 0..KEYSPACE, KEYSPACE..500_000, 7..20, 5..5] {
            let shares = fill_shares(range.clone());
            assert!(shares.len() <= FILL_CONNECTIONS && shares.len() == FILL_CONNECTIONS.min(range.len()));
            assert!(shares.iter().all(|s| !s.is_empty()), "{shares:?}");
            let joined: Vec<usize> = shares.iter().flat_map(|s| s.clone()).collect();
            assert_eq!(joined, range.clone().collect::<Vec<_>>());
            let (min, max) = (shares.iter().map(|s| s.len()).min(), shares.iter().map(|s| s.len()).max());
            assert!(max.unwrap_or(0) - min.unwrap_or(0) <= 1, "{shares:?}");
        }
    }

    #[test]
    fn lsm_activity_counts_flush_and_compaction_commits() {
        let serial = "[INFO] kv: CPU 0: flush of table 3 begins\r\n\
                      [INFO] kv: CPU 0: flush of table 3 commits\r\n\
                      [INFO] kv: CPU 2: flush of table 7 commits\n\
                      [INFO] kv: CPU 1: compaction of L0 into L1 commits\n\
                      [INFO] kv: CPU 1: compaction of L1 into L2 abandoned (no space)\n";
        assert_eq!(lsm_activity(serial), (2, 1));
        assert_eq!(lsm_activity(""), (0, 0));
        // The kernel's lines, as `lsm_activity` expects them.
        let lsm = std::fs::read_to_string(crate::workspace_root().join("kernel/src/kv/lsm.rs")).unwrap();
        assert!(lsm.contains(r#""kv: CPU {}: flush of table {} commits""#));
        assert!(lsm.contains(r#""kv: CPU {}: compaction of L{level} into L{out_level} commits""#));
    }

    /// Each WAL mode has its own files, so a durable run never lands in (or compares with) the wal-off baseline.
    #[test]
    fn each_wal_mode_has_its_own_latest_and_baseline() {
        assert_eq!(file_names(qemu::Wal::Off), ("latest.json", "baseline.json"));
        assert_eq!(file_names(qemu::Wal::On), ("latest-wal.json", "baseline-wal.json"));
        assert!(baseline_path(qemu::Wal::On).ends_with("bench/baseline-wal.json"));
        assert!(baseline_path(qemu::Wal::Off).ends_with("bench/baseline.json"));
        assert!(latest_path(qemu::Wal::On).ends_with("target/bench/latest-wal.json"));
        assert!(latest_path(qemu::Wal::Off).ends_with("target/bench/latest.json"));
    }

    fn with_wal(mut d: Value, wal: &str) -> Value {
        d["params"] = json!({ "sifrdb_wal": wal });
        d
    }

    #[test]
    fn a_run_is_never_compared_with_a_baseline_of_the_other_wal_mode() {
        let off = doc(&[("a", 1000.0, 1.0)], "kvm");
        assert_eq!(sifrdb_wal(&off), "off", "a document without the field ran with the WAL off");
        let on = with_wal(doc(&[("a", 100.0, 9.0)], "kvm"), "on");
        let e = compare(&off, &on).unwrap_err();
        assert!(e.contains("WAL off") && e.contains("with it on"), "{e}");
        assert!(compare(&on, &off).unwrap_err().contains("WAL on"));
        assert!(compare(&with_wal(off.clone(), "off"), &off).is_ok());
        assert_eq!(compare(&on, &on).unwrap().regressions(), 0);
    }

    #[test]
    fn ratios_need_the_same_durability_on_both_sides() {
        let on = with_wal(doc(&[("GET c1 P1", 2000.0, 0.5)], "kvm"), "on");
        let off = doc(&[("GET c1 P1", 2000.0, 0.5)], "kvm");
        let plain = with_redis(&[], &[("GET c1 P1", 1000.0, 1.0)]);
        let mut aof = plain.clone();
        aof["redis"]["persistence"] = json!("aof-always");
        let mut everysec = plain.clone();
        everysec["redis"]["persistence"] = json!("aof-everysec");
        assert_eq!(redis_persistence(&plain["redis"]), "none", "a section without the field ran without");
        assert!(ratios(&on, &plain).unwrap_err().contains("persistence `none` (needs `aof-always`)"));
        assert!(ratios(&off, &aof).unwrap_err().contains("persistence `aof-always` (needs `none`)"));
        assert!(ratios(&on, &everysec).is_err());
        assert_eq!(ratios(&on, &aof).unwrap().len(), 1);
        assert_eq!(ratios(&off, &plain).unwrap().len(), 1);
        // A baseline's section of the other durability is not a source, and is not kept on save.
        assert!(redis_source(&on, Some(&plain)).is_none());
        assert!(redis_source(&off, Some(&aof)).is_none());
        assert!(redis_source(&on, Some(&aof)).is_some());
        assert!(with_kept_redis(on.clone(), Some(&plain))["redis"].is_null());
        assert!(with_kept_redis(off.clone(), Some(&aof))["redis"].is_null());
        assert_eq!(with_kept_redis(on.clone(), Some(&aof))["redis"], aof["redis"]);
        // A run's own section of the wrong durability is still refused by the ratios.
        let mut own = on.clone();
        own["redis"] = plain["redis"].clone();
        assert_eq!(redis_source(&own, None).unwrap().1, "this run");
        assert!(ratios(&own, &own).is_err());
    }

    #[test]
    fn a_durable_run_records_its_wal_table_space_and_redis_persistence() {
        let env = Env {
            accel: "kvm",
            cpu: "host",
            net: Net::User,
            vhost: false,
            git: Value::Null,
            tool: "x",
            repeat: 1,
            wal: qemu::Wal::On,
        };
        let g = RedisGuest { persistence: "aof-always".into(), data_disk: Some(DATA_DISK.into()), ..guest() };
        let d = document(
            &[(case("GET", 1, 1), Ok(Metrics { rps: 1.0, p99_ms: 1.0, ..Metrics::default() }))],
            Some((&[(case("GET", 1, 1), Ok(Metrics { rps: 2.0, p99_ms: 1.0, ..Metrics::default() }))], &g)),
            &env,
        );
        assert_eq!(d["params"]["sifrdb_wal"], "on");
        assert_eq!(d["params"]["table_keyspace"], TABLE_KEYSPACE);
        assert_eq!(d["redis"]["persistence"], "aof-always");
        assert_eq!(d["redis"]["guest"]["data_disk"], "nvme");
        assert_eq!(expected_persistence(sifrdb_wal(&d)), "aof-always");
        assert!(persistence_mismatch(&d, &d["redis"]).is_none());
        assert_eq!(ratios(&d, &d).unwrap().len(), 1);
        // Wal off: no persistence, no data disk.
        let off = document(&[], Some((&[], &guest())), &Env { wal: qemu::Wal::Off, ..env });
        assert_eq!(
            (off["params"]["sifrdb_wal"].as_str(), off["redis"]["persistence"].as_str()),
            (Some("off"), Some("none"))
        );
        assert!(off["redis"]["guest"]["data_disk"].is_null());
    }

    fn doc(cases: &[(&str, f64, f64)], accel: &str) -> Value {
        let mut sifrdb = serde_json::Map::new();
        for &(key, rps, p99) in cases {
            sifrdb.insert(key.to_owned(), Metrics { rps, p99_ms: p99, ..Metrics::default() }.to_json(1000));
        }
        json!({ "schema": SCHEMA, "vm": { "accel": accel, "cpu": "host" }, "sifrdb": sifrdb, "redis": null })
    }

    /// The guest figures go into each case's entry (only where there are some), and a baseline without them (or with
    /// them) compares the same: `compare` reads only the metrics.
    #[test]
    fn guest_figures_are_attached_per_case_and_ignored_by_the_comparison() {
        let cases = [case("SET", 1, 1), case("GET", 1, 1)];
        let base = doc(&[("SET c1 P1", 1000.0, 1.0), ("GET c1 P1", 1000.0, 1.0)], "kvm");
        let mut latest = doc(&[("SET c1 P1", 500.0, 2.0), ("GET c1 P1", 1000.0, 1.0)], "kvm");
        let guest = json!({ "total": { "batches": 3 }, "cores": [] });
        attach_guests(&mut latest, &cases, &[Some(guest.clone()), None]);
        assert_eq!(latest["sifrdb"]["SET c1 P1"]["guest"], guest);
        assert!(latest["sifrdb"]["GET c1 P1"].get("guest").is_none());
        assert_eq!(latest["sifrdb"]["SET c1 P1"]["rps"], 500.0, "the metrics stay");
        for (old, new) in [(&base, &latest), (&latest, &base)] {
            let c = compare(old, new).unwrap();
            assert_eq!(c.deltas.len(), 2);
            assert!(c.missing.is_empty() && c.failed.is_empty() && c.notes.is_empty(), "{c:?}");
        }
        let c = compare(&base, &latest).unwrap();
        assert!(c.deltas["SET c1 P1"].regressed() && !c.deltas["GET c1 P1"].regressed());
        assert_eq!(c.regressions(), 1);
    }

    #[test]
    fn compare_flags_throughput_drops_and_p99_rises_beyond_the_limits() {
        let base = doc(&[("a", 1000.0, 1.0), ("b", 1000.0, 1.0), ("c", 1000.0, 1.0), ("d", 1000.0, 1.0)], "kvm");
        // a: -9% rps, +19% p99 (within); b: -11% rps; c: +21% p99; d: faster.
        let new = doc(&[("a", 910.0, 1.19), ("b", 890.0, 1.0), ("c", 1000.0, 1.21), ("d", 2000.0, 0.5)], "kvm");
        let c = compare(&base, &new).unwrap();
        assert!(!c.deltas["a"].regressed());
        assert!(c.deltas["b"].regressed());
        assert!(c.deltas["c"].regressed());
        assert!(!c.deltas["d"].regressed());
        assert!((c.deltas["b"].rps + 0.11).abs() < 1e-9);
        assert!((c.deltas["c"].p99 - 0.21).abs() < 1e-9);
        assert_eq!(c.regressions(), 2);
        assert!(c.missing.is_empty() && c.notes.is_empty());
        let x = case("X", 1, 1);
        let printed = table(&[(x, Ok(Metrics::default())), (x, Err("reset".to_owned()))], Some(&c));
        assert!(printed.contains("new"), "{printed}");
        assert!(printed.contains("X c1 P1                FAILED: reset"), "{printed}");
    }

    #[test]
    fn compare_reports_missing_cases_vm_changes_and_bad_baselines() {
        let base = doc(&[("a", 1000.0, 1.0), ("gone", 1.0, 1.0)], "kvm");
        let new = doc(&[("a", 1000.0, 1.0), ("added", 1.0, 1.0)], "tcg");
        let c = compare(&base, &new).unwrap();
        assert_eq!(c.missing, ["gone"]);
        assert_eq!(c.deltas.len(), 1);
        assert_eq!(c.regressions(), 0);
        assert!(c.notes[0].contains("accel"), "{:?}", c.notes);
        let mut old_schema = base.clone();
        old_schema["schema"] = json!(0);
        assert!(compare(&old_schema, &new).unwrap_err().contains("schema"));
        let mut broken = base.clone();
        broken["sifrdb"]["a"]["rps"] = json!("fast");
        assert!(compare(&broken, &new).unwrap_err().contains("`a`: no number `rps`"));
        assert!(compare(&json!({ "schema": SCHEMA }), &new).unwrap_err().contains("no `sifrdb` section"));
        // A zero baseline figure gives no change rather than a division by zero.
        let zero = doc(&[("a", 0.0, 0.0)], "tcg");
        assert_eq!(compare(&zero, &new).unwrap().deltas["a"], Delta { rps: 0.0, p99: 0.0 });
    }

    #[test]
    fn a_run_on_another_network_is_compared_but_never_flagged() {
        // A baseline from before `vm.net` existed ran on slirp.
        let base = doc(&[("a", 1000.0, 1.0), ("b", 1000.0, 1.0)], "kvm");
        assert_eq!(setup(&base), Setup { net: "user", vhost: false, client_threads: 1 });
        let mut new = doc(&[("a", 500.0, 3.0)], "kvm");
        new["sifrdb"]["b"] = json!({ "requests": 1, "error": "reset" });
        new["vm"]["net"] = json!("tap");
        new["vm"]["vhost"] = json!(true);
        let c = compare(&base, &new).unwrap();
        assert!(c.other_setup);
        assert!(c.deltas["a"].regressed(), "the delta itself is still computed");
        assert_eq!(c.failed, ["b"]);
        assert_eq!(c.regressions(), 0, "nothing is flagged across networks");
        assert!(c.notes.iter().any(|n| n.contains("another setup") && n.contains("net tap")), "{:?}", c.notes);
        let a = case("a", 1, 1);
        let printed = table(&[(a, Ok(Metrics::default()))], Some(&c));
        assert!(!printed.contains("REGRESSION") && printed.contains("another setup"), "{printed}");
        // vhost alone is another setup too; the same network is compared as before.
        let mut no_vhost = new.clone();
        no_vhost["vm"]["vhost"] = json!(false);
        assert!(compare(&no_vhost, &new).unwrap().other_setup);
        let same = compare(&new, &new).unwrap();
        assert!(!same.other_setup && same.notes.is_empty());
        let mut flagged = new.clone();
        flagged["sifrdb"]["a"]["rps"] = json!(100.0);
        assert_eq!(compare(&new, &flagged).unwrap().regressions(), 1);
        // The client's threads are part of the setup: a baseline without them ran with one.
        let mut threaded = flagged.clone();
        threaded["params"] = json!({ "client_threads": CLIENT_THREADS });
        let c = compare(&new, &threaded).unwrap();
        assert!(c.other_setup && c.regressions() == 0, "{c:?}");
        assert!(c.notes.iter().any(|n| n.contains("1 client threads") && n.contains("4 client threads")), "{c:?}");
        assert!(!compare(&threaded, &threaded).unwrap().other_setup);
    }

    fn guest() -> RedisGuest {
        RedisGuest {
            redis_version: "7.0.15".into(),
            os: "Linux".into(),
            image_sha512: "x".into(),
            persistence: "none".into(),
            data_disk: None,
        }
    }

    /// A run records its client threads in `params` and in its `redis` section, so both compare as one setup.
    #[test]
    fn a_run_records_its_client_threads_for_sifrdb_and_redis() {
        let env = Env {
            accel: "kvm",
            cpu: "host",
            net: Net::User,
            vhost: false,
            git: Value::Null,
            tool: "x",
            repeat: 1,
            wal: qemu::Wal::Off,
        };
        let guest = RedisGuest { redis_version: "7.0".into(), os: "Linux".into(), image_sha512: "x".into(), ..guest() };
        let d = document(&[], Some((&[], &guest)), &env);
        assert_eq!(setup(&d).client_threads, CLIENT_THREADS);
        assert_eq!(redis_setup(&d["redis"]), setup(&d));
        assert_eq!(redis_source(&d, None).map(|(_, from)| from), Some("this run"));
        // SifrDB ran without its write-ahead log, like Redis without persistence.
        assert_eq!(d["params"]["sifrdb_wal"], "off");
    }

    #[test]
    fn ratios_use_baseline_redis_figures_only_from_the_same_network() {
        let latest = doc(&[("GET c1 P1", 2000.0, 0.5)], "kvm");
        // A Redis section without `guest.vm` (schema 1 before 4.3a) was measured on slirp.
        let slirp_baseline = with_redis(&[], &[("GET c1 P1", 1000.0, 1.0)]);
        assert_eq!(redis_setup(&slirp_baseline["redis"]), Setup { net: "user", vhost: false, client_threads: 1 });
        let mut tap_latest = latest.clone();
        tap_latest["vm"]["net"] = json!("tap");
        assert!(redis_source(&latest, Some(&slirp_baseline)).is_some());
        assert!(redis_source(&tap_latest, Some(&slirp_baseline)).is_none());
        // A tap baseline whose Redis section is still slirp's (kept by an older save): the section's own tag counts,
        // not the baseline's VM.
        let mut mixed = slirp_baseline.clone();
        mixed["vm"]["net"] = json!("tap");
        assert!(redis_source(&tap_latest, Some(&mixed)).is_none());
        assert!(redis_source(&latest, Some(&mixed)).is_some());
        let mut tap_baseline = mixed.clone();
        tap_baseline["redis"]["guest"]["vm"] = json!({ "net": "tap", "vhost": false });
        assert_eq!(redis_source(&tap_latest, Some(&tap_baseline)).unwrap().1, "the baseline");
        // vhost is part of the network.
        tap_baseline["redis"]["guest"]["vm"]["vhost"] = json!(true);
        assert!(redis_source(&tap_latest, Some(&tap_baseline)).is_none());
        // Redis measured with other client threads is another setup.
        let mut threads = tap_baseline.clone();
        threads["redis"]["guest"]["vm"]["vhost"] = json!(false);
        assert!(redis_source(&tap_latest, Some(&threads)).is_some());
        threads["redis"]["client_threads"] = json!(CLIENT_THREADS);
        assert!(redis_source(&tap_latest, Some(&threads)).is_none());
        // This run's own Redis figures are always from its own network.
        let mut own = tap_latest.clone();
        own["redis"] = slirp_baseline["redis"].clone();
        assert_eq!(redis_source(&own, Some(&slirp_baseline)).unwrap().1, "this run");
    }

    #[test]
    fn saving_keeps_an_old_redis_section_only_from_the_same_network() {
        let slirp_old = with_redis(&[], &[("GET c1 P1", 1000.0, 1.0)]);
        let mut tap_run = doc(&[("GET c1 P1", 2000.0, 0.5)], "kvm");
        tap_run["vm"]["net"] = json!("tap");
        tap_run["vm"]["vhost"] = json!(true);
        assert!(with_kept_redis(tap_run.clone(), Some(&slirp_old))["redis"].is_null(), "slirp Redis under a tap run");
        let mut tap_old = slirp_old.clone();
        tap_old["redis"]["guest"]["vm"] = json!({ "net": "tap", "vhost": true });
        assert_eq!(with_kept_redis(tap_run.clone(), Some(&tap_old))["redis"], tap_old["redis"]);
        // A slirp run keeps a slirp section (also an untagged one), not a tap one.
        let slirp_run = doc(&[("GET c1 P1", 2000.0, 0.5)], "kvm");
        assert_eq!(with_kept_redis(slirp_run.clone(), Some(&slirp_old))["redis"], slirp_old["redis"]);
        assert!(with_kept_redis(slirp_run, Some(&tap_old))["redis"].is_null());
    }

    #[test]
    fn the_tap_address_is_the_guest_s_redis_port() {
        assert_eq!(tap_redis_addr().to_string(), "10.0.3.2:6379");
    }

    #[test]
    fn a_case_that_fails_now_is_a_regression_and_one_that_failed_before_is_not_compared() {
        let mut base = doc(&[("a", 1000.0, 1.0), ("b", 1000.0, 1.0)], "kvm");
        base["sifrdb"]["b"] = json!({ "requests": 1, "error": "reset" });
        let mut new = doc(&[("a", 1000.0, 1.0), ("b", 1000.0, 1.0)], "kvm");
        new["sifrdb"]["a"] = json!({ "requests": 1, "error": "reset" });
        let c = compare(&base, &new).unwrap();
        assert_eq!(c.failed, ["a"]);
        assert!(c.deltas.is_empty() && c.missing.is_empty());
        assert_eq!(c.regressions(), 1);
    }

    #[test]
    fn repeated_runs_combine_to_medians_or_the_first_failure() {
        let m = |rps| Ok(Metrics { rps, ..Metrics::default() });
        assert_eq!(combine(vec![m(1.0), m(3.0), m(2.0)]), m(2.0));
        assert_eq!(combine(vec![Err("x".to_owned())]), Err("x".to_owned()));
        assert_eq!(
            combine(vec![m(1.0), Err("x".to_owned()), Err("y".to_owned())]),
            Err("2 of 3 runs failed; first: x".to_owned())
        );
    }

    #[test]
    fn the_document_has_the_schema_and_saving_keeps_the_redis_section() {
        let results = [
            (case("SET", 8, 16), Ok(Metrics { rps: 5.0, ..Metrics::default() })),
            (case("GET", 1, 1), Err("reset".to_owned())),
        ];
        let env = Env {
            accel: "kvm",
            cpu: "host,+invtsc",
            net: Net::User,
            vhost: false,
            git: json!({"commit": "abc", "dirty": false}),
            tool: "t",
            repeat: 1,
            wal: qemu::Wal::Off,
        };
        let latest = document(&results, None, &env);
        assert_eq!(latest["schema"], json!(SCHEMA));
        assert_eq!(
            latest["vm"],
            json!({ "smp": 4, "mem": "4G", "accel": "kvm", "cpu": "host,+invtsc", "net": "user", "vhost": false })
        );
        assert_eq!(latest["git"]["commit"], json!("abc"));
        assert_eq!(latest["sifrdb"]["SET c8 P16"]["rps"], json!(5.0));
        assert_eq!(latest["sifrdb"]["SET c8 P16"]["requests"], json!(1_600_000));
        assert_eq!(latest["sifrdb"]["GET c1 P1"], json!({ "requests": 20_000, "error": "reset" }));
        assert!(latest["redis"].is_null());
        // The latest compares with itself without a change.
        assert_eq!(compare(&latest, &latest).unwrap().regressions(), 0);
        // Saving: an old baseline's redis section of the same setup is kept (one from before `client_threads`
        // ran with one thread: not); none, or a null one, leaves null.
        let untagged = json!({ "redis": { "cases": { "SET c8 P16": { "rps": 9.0 } } } });
        assert!(with_kept_redis(latest.clone(), Some(&untagged))["redis"].is_null(), "a one-thread Redis section kept");
        let old = json!({ "redis": { "client_threads": CLIENT_THREADS, "cases": { "SET c8 P16": { "rps": 9.0 } } } });
        assert_eq!(with_kept_redis(latest.clone(), Some(&old))["redis"], old["redis"]);
        assert!(with_kept_redis(latest.clone(), None)["redis"].is_null());
        assert!(with_kept_redis(latest.clone(), Some(&json!({ "redis": null })))["redis"].is_null());
        // A run that has its own redis section keeps it.
        let mut own = latest.clone();
        own["redis"] = json!({ "x": 1 });
        assert_eq!(with_kept_redis(own, Some(&old))["redis"], json!({ "x": 1 }));
    }

    #[test]
    fn the_redis_section_holds_the_guest_and_its_cases() {
        let results = [(case("GET", 1, 1), Ok(Metrics { rps: 7.0, ..Metrics::default() }))];
        let redis_results = [
            (case("GET", 1, 1), Ok(Metrics { rps: 9.0, p99_ms: 1.0, ..Metrics::default() })),
            (case("SET", 1, 1), Err("reset".to_owned())),
        ];
        let guest =
            RedisGuest { redis_version: "7.0.15".into(), os: "Linux 6.1".into(), image_sha512: "ab".into(), ..guest() };
        let env = Env {
            accel: "kvm",
            cpu: "host,+invtsc",
            net: Net::Tap,
            vhost: true,
            git: Value::Null,
            tool: "t",
            repeat: 1,
            wal: qemu::Wal::Off,
        };
        let latest = document(&results, Some((&redis_results, &guest)), &env);
        assert_eq!(latest["redis"]["guest"]["redis_version"], json!("7.0.15"));
        assert_eq!(latest["redis"]["guest"]["os"], json!("Linux 6.1"));
        assert_eq!(latest["redis"]["guest"]["image"], json!(redis_guest::IMAGE_NAME));
        assert_eq!(latest["redis"]["guest"]["image_sha512"], json!("ab"));
        assert_eq!(latest["redis"]["guest"]["vm"], latest["vm"]);
        assert_eq!((latest["vm"]["net"].as_str(), latest["vm"]["vhost"].as_bool()), (Some("tap"), Some(true)));
        assert_eq!(latest["redis"]["cases"]["GET c1 P1"]["rps"], json!(9.0));
        assert_eq!(latest["redis"]["cases"]["SET c1 P1"]["error"], json!("reset"));
        // Saving keeps this run's own section over an old baseline's.
        let old = json!({ "redis": { "cases": {} } });
        assert_eq!(with_kept_redis(latest.clone(), Some(&old))["redis"], latest["redis"]);
        // The ratios use this run's section.
        assert_eq!(redis_source(&latest, Some(&old)).unwrap().1, "this run");
        let r = ratios(&latest, &latest).unwrap();
        assert_eq!(r.len(), 1);
        assert!((r["GET c1 P1"].rps() - 7.0 / 9.0).abs() < 1e-12);
    }

    fn with_redis(sifrdb: &[(&str, f64, f64)], redis: &[(&str, f64, f64)]) -> Value {
        let mut d = doc(sifrdb, "kvm");
        let mut cases = serde_json::Map::new();
        for &(key, rps, p99) in redis {
            cases.insert(key.to_owned(), Metrics { rps, p99_ms: p99, ..Metrics::default() }.to_json(1000));
        }
        d["redis"] = json!({ "guest": { "redis_version": "7.0.15" }, "cases": cases });
        d
    }

    #[test]
    fn ratios_divide_sifrdb_by_redis_for_cases_both_have() {
        let latest = doc(&[("a", 2000.0, 0.5), ("b", 1000.0, 1.0), ("c", 10.0, 1.0), ("failed", 1.0, 1.0)], "kvm");
        let mut latest = latest;
        latest["sifrdb"]["failed"] = json!({ "requests": 1, "error": "reset" });
        let baseline = with_redis(
            &[],
            &[("a", 1000.0, 1.0), ("b", 4000.0, 0.25), ("c", 0.0, 1.0), ("failed", 1.0, 1.0), ("only-redis", 1.0, 1.0)],
        );
        let r = ratios(&latest, &baseline).unwrap();
        // c: no Redis throughput, no ratio; failed: no SifrDB figures; only-redis: not run.
        assert_eq!(r.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!((r["a"].rps(), r["a"].p99()), (2.0, 0.5));
        assert_eq!((r["b"].rps(), r["b"].p99()), (0.25, 4.0));
        assert_eq!(r["b"].redis_rps, 4000.0);
        // A baseline whose redis section is missing or broken gives an error, not empty ratios.
        assert!(ratios(&latest, &doc(&[], "kvm")).unwrap_err().contains("no `redis/cases` section"));
        let mut broken = baseline.clone();
        broken["redis"]["cases"]["a"]["p99_ms"] = json!("slow");
        assert!(ratios(&latest, &broken).unwrap_err().contains("`a`: no number `p99_ms`"));
    }

    #[test]
    fn ratio_sources_and_table() {
        let latest = doc(&[("GET c1 P1", 2000.0, 0.5)], "kvm");
        let baseline = with_redis(&[], &[("GET c1 P1", 1000.0, 1.0)]);
        // No redis section anywhere: no ratios; the baseline's when this run has none.
        assert!(redis_source(&latest, None).is_none());
        assert!(redis_source(&latest, Some(&latest)).is_none());
        assert_eq!(redis_source(&latest, Some(&baseline)).unwrap().1, "the baseline");
        // A baseline of another schema is not used.
        let mut old = baseline.clone();
        old["schema"] = json!(0);
        assert!(redis_source(&latest, Some(&old)).is_none());
        let printed = ratio_table(&matrix(qemu::Wal::Off), &ratios(&latest, &baseline).unwrap());
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines.len(), 2, "{printed}");
        assert!(lines[0].starts_with("case") && lines[0].contains("x rps") && lines[0].contains("x p99"));
        assert!(
            lines[1].starts_with("GET c1 P1") && lines[1].contains(" 2.00 ") && lines[1].ends_with(" 0.50"),
            "{printed}"
        );
    }

    #[test]
    fn json_files_round_trip_and_a_missing_one_is_none() {
        let dir = crate::target_dir().join(format!("bench-test-{}", std::process::id()));
        let path = dir.join("x.json");
        assert_eq!(read_json(&path).unwrap(), None);
        let v = json!({ "schema": SCHEMA, "a": [1, 2] });
        write_json(&path, &v).unwrap();
        assert_eq!(read_json(&path).unwrap(), Some(v));
        fs::write(&path, "{").unwrap();
        assert!(read_json(&path).unwrap_err().to_string().contains("parsing"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
