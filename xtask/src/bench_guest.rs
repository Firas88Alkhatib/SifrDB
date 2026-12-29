//! The guest's storage counters for `cargo xtask bench --wal on` (roadmap 7.5a): where a durable write's time goes.
//!
//! With durability on, the guest's quiet-period report (`kernel/src/net/echo.rs`, printed `REPORT_AFTER`, 500 ms,
//! after the boot CPU's last work) has one `wal: core <n>: key=value ...` and one `lsm: core <n>: key=value ...` line
//! per core (`kernel/src/kv/wal.rs` and `lsm.rs`, `print_report`). The counters are totals since boot, except the
//! `*_max_ns` ones, which the guest resets at each report (the largest since the previous one). The bench waits for a
//! complete set after each fill and after each case (`wait_report`); a case's figures are the difference between the
//! set after it and the set before it (`deltas`), stored as the case's `guest` object (`guest_json`) and printed as a
//! table (`table`).

use std::{
    collections::BTreeMap,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::qemu;

/// The kernel's WAL report prefix (`kernel/src/kv/wal.rs`, `WAL_REPORT`).
pub const WAL_REPORT: &str = "wal: core ";
/// The kernel's LSM report prefix (`kernel/src/kv/lsm.rs`, `LSM_REPORT`).
pub const LSM_REPORT: &str = "lsm: core ";
/// How long the guest may take to print a full set after traffic stopped: it prints 500 ms after the boot CPU's last
/// work (closing the case's connections included), the other cores at once on its message.
pub const REPORT_WAIT: Duration = Duration::from_secs(5);
/// How often the serial output is looked at while waiting.
const POLL: Duration = Duration::from_millis(25);

/// One report line's counters, by name.
pub type Counters = BTreeMap<String, u64>;

/// One core's two lines of a report set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreCounters {
    pub wal: Counters,
    pub lsm: Counters,
}

/// A full report set: every core's counters, by core index.
pub type Report = Vec<CoreCounters>;

/// Parses one report line with `prefix` (anything may come before it): its core and counters. `None` unless every
/// word after `<core>:` is `name=<u64>`.
pub fn parse_line(line: &str, prefix: &str) -> Option<(usize, Counters)> {
    let rest = &line[line.find(prefix)? + prefix.len()..];
    let (core, fields) = rest.split_once(':')?;
    let core = core.parse().ok()?;
    let mut counters = Counters::new();
    for word in fields.split_whitespace() {
        let (name, value) = word.split_once('=')?;
        if name.is_empty() {
            return None;
        }
        counters.insert(name.to_owned(), value.parse().ok()?);
    }
    (!counters.is_empty()).then_some((core, counters))
}

/// The latest full set in `serial` for `cores` cores: each core's last WAL and LSM lines among the complete lines
/// (an unterminated last line is still being written). `None` until every core has both.
pub fn latest_report(serial: &str, cores: usize) -> Option<Report> {
    let complete = &serial[..serial.rfind('\n')?];
    let mut wal: Vec<Option<Counters>> = vec![None; cores];
    let mut lsm: Vec<Option<Counters>> = vec![None; cores];
    for line in complete.lines() {
        for (prefix, slots) in [(WAL_REPORT, &mut wal), (LSM_REPORT, &mut lsm)] {
            if let Some((core, c)) = parse_line(line, prefix)
                && let Some(slot) = slots.get_mut(core)
            {
                *slot = Some(c);
            }
        }
    }
    wal.into_iter().zip(lsm).map(|(w, l)| Some(CoreCounters { wal: w?, lsm: l? })).collect()
}

/// Waits (up to `REPORT_WAIT`) for a full set printed after byte `from` of `service`'s output; `None` if none came.
pub fn wait_report(service: &qemu::Service, from: usize) -> Option<Report> {
    let deadline = Instant::now() + REPORT_WAIT;
    loop {
        let out = service.output();
        let text = String::from_utf8_lossy(out.get(from..).unwrap_or_default());
        if let Some(r) = latest_report(&text, qemu::VM_SMP as usize) {
            return Some(r);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(POLL);
    }
}

/// Whether a counter is a largest value since the previous report (taken as is, not differenced).
fn is_max(name: &str) -> bool {
    name.ends_with("_max_ns")
}

/// One line's counters between two reports: `after - before` for totals (0 if the counter went back, which only a
/// restart would do), `after`'s own value for the `*_max_ns` ones.
fn delta(before: &Counters, after: &Counters) -> Counters {
    after
        .iter()
        .map(|(k, &v)| {
            let d = if is_max(k) { v } else { v.saturating_sub(before.get(k).copied().unwrap_or(0)) };
            (k.clone(), d)
        })
        .collect()
}

/// Every core's counters between the sets `before` and `after` (cores missing from `before` count from 0).
pub fn deltas(before: &Report, after: &Report) -> Report {
    let empty = CoreCounters::default();
    after
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let b = before.get(i).unwrap_or(&empty);
            CoreCounters { wal: delta(&b.wal, &a.wal), lsm: delta(&b.lsm, &a.lsm) }
        })
        .collect()
}

/// The cores' counters together: totals summed, `*_max_ns` the largest.
pub fn total(cores: &Report) -> CoreCounters {
    let merge = |pick: fn(&CoreCounters) -> &Counters| {
        let mut out = Counters::new();
        for c in cores {
            for (k, &v) in pick(c) {
                let slot = out.entry(k.clone()).or_insert(0);
                *slot = if is_max(k) { (*slot).max(v) } else { *slot + v };
            }
        }
        out
    };
    CoreCounters { wal: merge(|c| &c.wal), lsm: merge(|c| &c.lsm) }
}

fn get(c: &Counters, name: &str) -> u64 {
    c.get(name).copied().unwrap_or(0)
}

/// `total / n` (0 when `n` is 0).
fn per(total: u64, n: u64) -> f64 {
    if n == 0 { 0.0 } else { total as f64 / n as f64 }
}

const NS_PER_MS: f64 = 1e6;

/// The figures of one core's (or the total's) counters that the `guest` object keeps.
pub fn summary(c: &CoreCounters) -> Value {
    let (w, l) = (&c.wal, &c.lsm);
    let batches = get(w, "batches");
    let ms_per_batch = |name: &str| per(get(w, name), batches) / NS_PER_MS;
    let (local, remote) = (get(w, "local_waits"), get(w, "remote_waits"));
    json!({
        "batches": batches,
        "records": get(w, "records"),
        "records_per_batch": per(get(w, "records"), batches),
        "sectors_per_batch": per(get(w, "sectors"), batches),
        "commit_ms_mean": ms_per_batch("commit_ns"),
        "write_ms_mean": ms_per_batch("write_ns"),
        "write_ms_max": get(w, "write_max_ns") as f64 / NS_PER_MS,
        "flush_ms_mean": ms_per_batch("flush_ns"),
        "flush_ms_max": get(w, "flush_max_ns") as f64 / NS_PER_MS,
        "local_waits": local,
        "local_wait_ms_mean": per(get(w, "local_wait_ns"), local) / NS_PER_MS,
        "remote_waits": remote,
        "remote_wait_ms_mean": per(get(w, "remote_wait_ns"), remote) / NS_PER_MS,
        "stalled": get(w, "stalled"),
        "local_busy": get(w, "local_busy"),
        // The shared device flush (roadmap 7.5b): flushes joined (batches, table and manifest writes), device flushes
        // led; over the total, joins per device flush is how many writers one host flush carried.
        "flush_joins": get(w, "flush_joins"),
        "flush_led": get(w, "flush_led"),
        "joins_per_flush": per(get(w, "flush_joins"), get(w, "flush_led")),
        "table_reads": get(l, "reads"),
        "blocks_read": get(l, "blocks_read"),
        "table_read_ms_mean": per(get(l, "read_ns"), get(l, "reads")) / NS_PER_MS,
        "cache_hits": get(l, "cache_hits"),
        "cache_misses": get(l, "cache_misses"),
        "freezes": get(l, "freezes"),
        "flushes": get(l, "flushes"),
        "compactions": get(l, "compactions"),
    })
}

/// A case's `guest` object: the total over the cores and each core's figures (`summary`).
pub fn guest_json(cores: &Report) -> Value {
    json!({
        "total": summary(&total(cores)),
        "cores": cores.iter().map(summary).collect::<Vec<_>>(),
    })
}

/// The `guest` objects as a table, one row per case (`rows`: the case's key and its object, if any), from the totals.
pub fn table(rows: &[(String, Option<&Value>)]) -> String {
    let mut s = format!(
        "{:<22} {:>7} {:>6} {:>13} {:>13} {:>7} {:>5} {:>7} {:>7} {:>8} {:>7} {:>7} {:>7} {:>7}\n",
        "case",
        "batches",
        "rec/b",
        "write ms m/x",
        "flush ms m/x",
        "flushes",
        "j/fl",
        "waits L",
        "waits R",
        "wait ms",
        "reads",
        "blocks",
        "hits",
        "misses"
    );
    for (key, guest) in rows {
        let Some(t) = guest.and_then(|g| g.get("total")) else {
            s.push_str(&format!("{key:<22} no guest report\n"));
            continue;
        };
        let f = |name: &str| t.get(name).and_then(Value::as_f64).unwrap_or(0.0);
        let (local, remote) = (f("local_waits"), f("remote_waits"));
        let waits = local + remote;
        let wait_ms = if waits > 0.0 {
            (f("local_wait_ms_mean") * local + f("remote_wait_ms_mean") * remote) / waits
        } else {
            0.0
        };
        s.push_str(&format!(
            "{key:<22} {:>7.0} {:>6.1} {:>6.2}/{:<6.2} {:>6.2}/{:<6.2} {:>7.0} {:>5.2} {:>7.0} {:>7.0} {:>8.2} {:>7.0} \
             {:>7.0} {:>7.0} {:>7.0}\n",
            f("batches"),
            f("records_per_batch"),
            f("write_ms_mean"),
            f("write_ms_max"),
            f("flush_ms_mean"),
            f("flush_ms_max"),
            f("flush_led"),
            f("joins_per_flush"),
            local,
            remote,
            wait_ms,
            f("table_reads"),
            f("blocks_read"),
            f("cache_hits"),
            f("cache_misses")
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(prefix: &str, core: usize, fields: &str) -> String {
        format!("{prefix}{core}: {fields}\n")
    }

    #[test]
    fn report_lines_parse_into_named_counters() {
        let (core, c) = parse_line("[x] wal: core 2: batches=3 records=40 write_max_ns=7", WAL_REPORT).unwrap();
        assert_eq!(core, 2);
        assert_eq!(c["batches"], 3);
        assert_eq!(c["records"], 40);
        assert_eq!(c["write_max_ns"], 7);
        // Other lines, other prefixes, and malformed words are not report lines.
        for bad in [
            "wal: core 2: batches=x",
            "wal: core 2: batches",
            "wal: core 2: =4",
            "wal: core x: batches=1",
            "wal: core 2:",
            "kv: report: 3 connections",
            "net: core 0: 5 frames in",
        ] {
            assert_eq!(parse_line(bad, WAL_REPORT), None, "{bad}");
        }
        assert_eq!(parse_line("lsm: core 1: reads=5", WAL_REPORT), None);
        assert_eq!(parse_line("lsm: core 1: reads=5", LSM_REPORT).map(|(c, m)| (c, m["reads"])), Some((1, 5)));
    }

    #[test]
    fn a_report_needs_both_lines_of_every_core_and_takes_the_last_ones() {
        let mut serial = String::new();
        for core in 0..2 {
            serial.push_str(&line(WAL_REPORT, core, "batches=1"));
            serial.push_str(&line(LSM_REPORT, core, "reads=1"));
        }
        serial.push_str("[INFO] kv: CPU 0: flush of table 3 commits\n");
        assert_eq!(latest_report(&serial, 3), None, "core 2 is missing");
        let r = latest_report(&serial, 2).unwrap();
        assert_eq!(r.len(), 2);
        // A later line of a core replaces its earlier one; an unterminated one is still being written.
        serial.push_str(&line(WAL_REPORT, 1, "batches=9"));
        serial.push_str("wal: core 0: batches=7");
        let r = latest_report(&serial, 2).unwrap();
        assert_eq!((r[0].wal["batches"], r[1].wal["batches"]), (1, 9));
        // A core outside the VM's count is ignored; nothing complete yet is none.
        assert!(latest_report(&format!("{serial}\n{}", line(WAL_REPORT, 5, "batches=1")), 2).is_some());
        assert_eq!(latest_report("wal: core 0: batches=1", 1), None);
    }

    fn core(wal: &[(&str, u64)], lsm: &[(&str, u64)]) -> CoreCounters {
        let m = |v: &[(&str, u64)]| v.iter().map(|(k, n)| ((*k).to_owned(), *n)).collect();
        CoreCounters { wal: m(wal), lsm: m(lsm) }
    }

    #[test]
    fn a_case_s_figures_are_differences_except_the_largest_times() {
        let before = vec![
            core(&[("batches", 10), ("records", 100), ("write_ns", 1_000_000), ("write_max_ns", 900)], &[("reads", 5)]),
            core(&[("batches", 1)], &[("reads", 0)]),
        ];
        let after = vec![
            core(
                &[("batches", 14), ("records", 180), ("write_ns", 9_000_000), ("write_max_ns", 3_000_000)],
                &[("reads", 25)],
            ),
            core(&[("batches", 3)], &[("reads", 2), ("cache_hits", 4)]),
        ];
        let d = deltas(&before, &after);
        assert_eq!(d[0].wal["batches"], 4);
        assert_eq!(d[0].wal["records"], 80);
        assert_eq!(d[0].wal["write_ns"], 8_000_000);
        assert_eq!(d[0].wal["write_max_ns"], 3_000_000, "the largest since the last report, as reported");
        assert_eq!(d[0].lsm["reads"], 20);
        assert_eq!((d[1].wal["batches"], d[1].lsm["cache_hits"]), (2, 4), "a new counter counts from 0");
        // A counter that went back (a restart) gives 0, not a wrapped number.
        assert_eq!(deltas(&after, &before)[0].wal["batches"], 0);

        let t = total(&d);
        assert_eq!(t.wal["batches"], 6);
        assert_eq!(t.lsm["reads"], 22);
        let g = guest_json(&d);
        let tot = &g["total"];
        assert_eq!(tot["batches"], 6);
        assert_eq!(tot["records_per_batch"], 80.0 / 6.0);
        assert_eq!(tot["write_ms_mean"], 8.0 / 6.0);
        assert_eq!(tot["write_ms_max"], 3.0);
        assert_eq!(tot["table_reads"], 22);
        assert_eq!(g["cores"][0]["records_per_batch"], 20.0);
        assert_eq!(g["cores"][1]["write_ms_mean"], 0.0);
        assert_eq!(g["cores"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_table_has_a_row_per_case_and_says_when_a_report_is_missing() {
        let g = guest_json(&vec![core(
            &[("batches", 2), ("records", 30), ("local_waits", 1), ("flush_joins", 9), ("flush_led", 4)],
            &[("reads", 7)],
        )]);
        assert_eq!(g["total"]["joins_per_flush"], 2.25);
        let t = table(&[("SET c1 P1".to_owned(), Some(&g)), ("GET c1 P1".to_owned(), None)]);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 3, "{t}");
        assert!(lines[1].starts_with("SET c1 P1") && lines[1].contains("15.0") && lines[1].contains(" 2.25 "), "{t}");
        assert!(lines[2].contains("no guest report"), "{t}");
    }

    /// The kernel prints the lines this parser reads (same prefixes, the names the summary uses).
    #[test]
    fn matches_the_kernels_format() {
        let root = crate::workspace_root().join("kernel/src/kv");
        let wal = std::fs::read_to_string(root.join("wal.rs")).unwrap();
        let lsm = std::fs::read_to_string(root.join("lsm.rs")).unwrap();
        assert!(wal.contains(&format!("pub const WAL_REPORT: &str = \"{WAL_REPORT}\";")));
        assert!(lsm.contains(&format!("pub const LSM_REPORT: &str = \"{LSM_REPORT}\";")));
        for name in [
            "batches",
            "records",
            "sectors",
            "commit_ns",
            "write_ns",
            "write_max_ns",
            "flush_ns",
            "flush_max_ns",
            "local_waits",
            "local_wait_ns",
            "remote_waits",
            "remote_wait_ns",
            "stalled",
            "local_busy",
            "flush_joins",
            "flush_led",
        ] {
            assert!(wal.contains(&format!(" {name}={{}}")) || wal.contains(&format!("{{}}: {name}={{}}")), "{name}");
        }
        for name in
            ["reads", "blocks_read", "read_ns", "cache_hits", "cache_misses", "freezes", "flushes", "compactions"]
        {
            assert!(lsm.contains(&format!(" {name}={{}}")) || lsm.contains(&format!("{{}}: {name}={{}}")), "{name}");
        }
    }
}
