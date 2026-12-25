//! `cargo xtask e2e --net tap` and `ci`'s `e2e-tap` stage (roadmap 4.3b): the release image on the host tap device
//! with one virtio-net queue pair per core (multiqueue, vhost when usable), checked from the host over real sockets.
//!
//! 1. **Spread**: [`WAVES`] waves of [`WAVE`] Redis connections held open at once, each with a SET and a GET of its own
//!    key; every reply is checked. The guest's per-core report lines (`net: core <i>: ...`, printed by each core once
//!    it is idle) must then count every connection, accepted on at least two cores.
//! 2. **A flow that changes queue**: [`MOVERS`] connections do a round trip, stay idle for [`IDLE`] (past the tun
//!    driver's flow-table expiry, `TUN_FLOW_EXPIRE` = 3 s, swept by a timer of the same period), then another. After
//!    the expiry tun picks each flow's receive queue by its own hash again, so most of the second round trips' first
//!    segments land on a core that does not own the connection; the guest must forward them to the owner (its
//!    `steered out` counts grow) and every round trip must still succeed. Idle cores sleep (roadmap 4.3c, ADR 0009):
//!    every reporting core must have halted, and the round trips after the idle period must have woken at least one
//!    core through its queue's interrupt (`device wakes`).
//!
//! The host side of the tap is shared by every run on this machine: one VM at a time (`qemu::claim_tap`); `ci` skips
//! the stage with the reason when the tap is missing or busy ([`claim`]).

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use crate::{
    Profile, Result,
    e2e::{self, Tagged},
    image,
    output::Log,
    qemu::{self, Service},
};

/// Connections held open at once in the spread check, and how many such waves.
pub const WAVE: usize = 12;
pub const WAVES: usize = 4;
/// Connections of the queue-change check.
pub const MOVERS: usize = 16;
/// Idle time of the queue-change check: past tun's 3 s flow expiry and its 3 s sweep, with margin.
pub const IDLE: Duration = Duration::from_secs(8);
/// Per-socket I/O timeout.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the guest may take to print its reports after traffic stopped (it prints 500 ms after its last work).
const REPORT_WAIT: Duration = Duration::from_secs(10);
/// The kernel's report prefix (`kernel/src/net/echo.rs`, `NET_REPORT`).
pub const NET_REPORT: &str = "net: core ";
/// The QEMU lifetime beyond the boot wait.
const CHECKS_BUDGET: Duration = Duration::from_secs(120);

/// What the checks saw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TapNumbers {
    /// Redis connections opened and answered (both checks).
    pub connections: usize,
    /// Cores that accepted at least one of them.
    pub serving_cores: usize,
    /// Frames the guest's cores forwarded to their owners after the idle period (the queue changes it handled).
    pub steered_after_idle: u64,
}

/// One core's report line: `net: core <i>: <a> frames in, <b> steered out, <c> ARP copies out, <d> forwarded in, <e>
/// send drops, <f> receive drops; <g> kv connections, <h> echo connections; <j> halts, <k> device wakes, <l> spurious
/// wakes; sleeps called off: <m> busy, <n> cannot arm, <o> work, <p> past deadline`. `steered out` counts TCP frames
/// only (sent to the core owning their flow); the copies of ARP replies every core gets are `ARP copies out`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreReport {
    pub core: usize,
    pub frames_in: u64,
    pub steered_out: u64,
    pub arp_copies_out: u64,
    pub forwarded_in: u64,
    pub send_drops: u64,
    pub receive_drops: u64,
    pub kv_connections: u64,
    pub echo_connections: u64,
    /// Times the core came back from `hlt` (ADR 0009: idle cores sleep).
    pub halts: u64,
    /// Halts its device's interrupt ended.
    pub device_wakes: u64,
    /// Device wakes whose next pass found nothing.
    pub spurious_wakes: u64,
    /// Sleeps called off: the device had work, could not arm its interrupt, the re-check found work, the device's
    /// deadline had passed.
    pub calloff_busy: u64,
    pub calloff_cannot_arm: u64,
    pub calloff_work: u64,
    pub calloff_past_deadline: u64,
}

/// Parses a core's report line (anything may come before the prefix); `None` unless it has exactly that shape.
pub fn parse_core_report(line: &str) -> Option<CoreReport> {
    let rest = &line[line.find(NET_REPORT)? + NET_REPORT.len()..];
    let words: String = rest.chars().filter(|c| !c.is_ascii_digit()).collect();
    let shape = ": frames in, steered out, ARP copies out, forwarded in, send drops, receive drops; kv connections, echo \
                 connections; halts, device wakes, spurious wakes; sleeps called off: busy, cannot arm, work, past \
                 deadline";
    if words.split_whitespace().collect::<Vec<_>>().join(" ") != shape {
        return None;
    }
    let mut numbers = rest.split(|c: char| !c.is_ascii_digit()).filter(|w| !w.is_empty()).map(str::parse::<u64>);
    let mut next = || numbers.next()?.ok();
    Some(CoreReport {
        core: usize::try_from(next()?).ok()?,
        frames_in: next()?,
        steered_out: next()?,
        arp_copies_out: next()?,
        forwarded_in: next()?,
        send_drops: next()?,
        receive_drops: next()?,
        kv_connections: next()?,
        echo_connections: next()?,
        halts: next()?,
        device_wakes: next()?,
        spurious_wakes: next()?,
        calloff_busy: next()?,
        calloff_cannot_arm: next()?,
        calloff_work: next()?,
        calloff_past_deadline: next()?,
    })
}

/// The last complete report line of each core in `output`.
pub fn latest_reports(output: &[u8]) -> BTreeMap<usize, CoreReport> {
    let text = String::from_utf8_lossy(output);
    text.split_inclusive('\n')
        .filter(|raw| raw.ends_with('\n'))
        .filter_map(parse_core_report)
        .map(|r| (r.core, r))
        .collect()
}

/// The tap's lease for this run's VM (held through its boot: `run_image`), or why the tap cannot be used now
/// (missing, wrong, or held by another VM or xtask run): `ci` then skips the stage with this reason.
pub fn claim() -> std::result::Result<qemu::TapLease, String> {
    qemu::claim_tap().map_err(|e| e.to_string())
}

/// Builds the release image and runs the checks (`cargo xtask e2e --net tap`).
pub fn run(boot_timeout: Duration, log: &Log) -> Result<TapNumbers> {
    let image = image::build_logged(&e2e::build_options(Profile::Release), log)?;
    run_image(&image, boot_timeout, &Tagged::new(log, "tap, release"), None)
}

/// One line of the numbers.
pub fn summary(n: &TapNumbers) -> String {
    format!(
        "{} Redis connections answered on {} cores; {} frames forwarded to their owner after {} s idle",
        n.connections,
        n.serving_cores,
        n.steered_after_idle,
        IDLE.as_secs()
    )
}

/// Boots `image` on the tap and runs the checks; QEMU's output goes to `log` if anything failed.
/// `lease`: the tap lease the caller holds (claimed if `None`).
pub fn run_image(
    image: &Path,
    boot_timeout: Duration,
    log: &Tagged,
    lease: Option<qemu::TapLease>,
) -> Result<TapNumbers> {
    let start = Instant::now();
    let mut service =
        e2e::boot_tap(image, qemu::QemuOptions::default(), boot_timeout, boot_timeout + CHECKS_BUDGET, log, lease)?;
    log.line(&format!("e2e: guest up on tap {} after {:.1} s", qemu::TAP_DEV, start.elapsed().as_secs_f64()));
    let addr: SocketAddr = format!("{}:{}", qemu::TAP_GUEST_IP, qemu::GUEST_REDIS_PORT).parse()?;
    let result = checks(&mut service, addr, log);
    let output = service.stop();
    match result {
        Ok(numbers) => {
            log.line(&format!(
                "e2e: tap checks passed in {:.1} s: {}",
                start.elapsed().as_secs_f64(),
                summary(&numbers)
            ));
            Ok(numbers)
        }
        Err(e) => {
            log.line("e2e: QEMU output:");
            log.block(&output);
            Err(e)
        }
    }
}

fn checks(service: &mut Service, addr: SocketAddr, log: &Tagged) -> Result<TapNumbers> {
    // 1. Spread.
    let mut opened = 0;
    for wave in 0..WAVES {
        let mut conns = Vec::with_capacity(WAVE);
        for i in 0..WAVE {
            conns.push(connect(addr).map_err(|e| format!("wave {wave}, connection {i}: {e}"))?);
        }
        for (i, conn) in conns.iter_mut().enumerate() {
            let key = format!("e2e:tap:{wave}:{i}");
            round_trip(conn, &key, &format!("v{wave}.{i}")).map_err(|e| format!("{key}: {e}"))?;
        }
        opened += conns.len();
    }
    let reports = wait_for_reports(service, |r| total(r, |c| c.kv_connections) >= opened as u64)
        .ok_or_else(|| format!("the guest's reports did not count {opened} Redis connections"))?;
    let serving_cores = reports.values().filter(|r| r.kv_connections > 0).count();
    log.line(&format!("e2e: {opened} connections over {serving_cores} cores: {}", describe(&reports)));
    if serving_cores < 2 {
        return Err(format!("only {serving_cores} core(s) accepted connections: {}", describe(&reports)).into());
    }
    let drops: u64 = reports.values().map(|r| r.send_drops + r.receive_drops).sum();
    if drops != 0 {
        log.line(&format!("e2e: note: {drops} forwarded frames dropped (TCP retransmitted them)"));
    }

    // 2. A flow that changes queue.
    let mut movers = Vec::with_capacity(MOVERS);
    for i in 0..MOVERS {
        let mut conn = connect(addr).map_err(|e| format!("mover {i}: {e}"))?;
        round_trip(&mut conn, &format!("e2e:tap:mover:{i}"), "before").map_err(|e| format!("mover {i}: {e}"))?;
        movers.push(conn);
    }
    opened += MOVERS;
    let settled = wait_for_reports(service, |r| total(r, |c| c.kv_connections) >= opened as u64)
        .ok_or("the guest's reports did not count the idle connections")?;
    let before = total(&settled, |c| c.steered_out);
    thread::sleep(IDLE);
    for (i, conn) in movers.iter_mut().enumerate() {
        round_trip(conn, &format!("e2e:tap:mover:{i}"), "after").map_err(|e| format!("mover {i} after idle: {e}"))?;
    }
    let after = wait_for_reports(service, |r| total(r, |c| c.steered_out) > before).ok_or_else(|| {
        format!(
            "no frame was forwarded to its owner after {} s idle ({before} before): tun kept every flow on its queue",
            IDLE.as_secs()
        )
    })?;
    let steered_after_idle = total(&after, |c| c.steered_out) - before;
    log.line(&format!("e2e: after {} s idle: {}", IDLE.as_secs(), describe(&after)));
    // ADR 0009: idle serving cores sleep, and the NIC's interrupt wakes them (the round trips after the idle period).
    let never_halted: Vec<usize> = after.values().filter(|r| r.halts == 0).map(|r| r.core).collect();
    if !never_halted.is_empty() {
        return Err(format!("cores {never_halted:?} never halted while idle: {}", describe(&after)).into());
    }
    if total(&after, |c| c.device_wakes) == 0 {
        return Err(
            format!("no core was woken by its queue's interrupt after the idle period: {}", describe(&after)).into()
        );
    }
    Ok(TapNumbers { connections: opened, serving_cores, steered_after_idle })
}

fn total(reports: &BTreeMap<usize, CoreReport>, field: impl Fn(&CoreReport) -> u64) -> u64 {
    reports.values().map(field).sum()
}

fn describe(reports: &BTreeMap<usize, CoreReport>) -> String {
    reports
        .values()
        .map(|r| {
            format!(
                "core {}: {} kv conns, {} in, {} steered out, {} forwarded in, {} halts, {} device wakes ({} \
                 spurious), sleeps called off: {} busy, {} cannot arm, {} work, {} past deadline",
                r.core,
                r.kv_connections,
                r.frames_in,
                r.steered_out,
                r.forwarded_in,
                r.halts,
                r.device_wakes,
                r.spurious_wakes,
                r.calloff_busy,
                r.calloff_cannot_arm,
                r.calloff_work,
                r.calloff_past_deadline
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Waits until the latest report of every core that printed one satisfies `done` (polled), or `REPORT_WAIT`.
fn wait_for_reports(
    service: &mut Service,
    done: impl Fn(&BTreeMap<usize, CoreReport>) -> bool,
) -> Option<BTreeMap<usize, CoreReport>> {
    let deadline = Instant::now() + REPORT_WAIT;
    loop {
        let reports = latest_reports(&service.output());
        if done(&reports) {
            return Some(reports);
        }
        if Instant::now() >= deadline || service.exited().is_some() {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn connect(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// A RESP array of bulk strings.
pub fn command(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n{a}\r\n", a.len()).as_bytes());
    }
    out
}

/// SET `key` `value`, then GET `key`, on one connection: `+OK` and the value back.
fn round_trip(conn: &mut TcpStream, key: &str, value: &str) -> std::result::Result<(), String> {
    let mut request = command(&["SET", key, value]);
    request.extend_from_slice(&command(&["GET", key]));
    conn.write_all(&request).map_err(|e| format!("write: {e}"))?;
    let expected = format!("+OK\r\n${}\r\n{value}\r\n", value.len()).into_bytes();
    let mut got = vec![0; expected.len()];
    conn.read_exact(&mut got).map_err(|e| format!("read: {e} (got {:?})", String::from_utf8_lossy(&got)))?;
    if got != expected {
        return Err(format!(
            "replied {:?}, expected {:?}",
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(&expected)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "net: core 2: 37363 frames in, 14 steered out, 3 ARP copies out, 21 forwarded in, 0 send drops, 1 \
                        receive drops; 13 kv connections, 5 echo connections; 812 halts, 640 device wakes, 7 spurious \
                        wakes; sleeps called off: 4 busy, 0 cannot arm, 95 work, 12 past deadline";

    #[test]
    fn parses_the_kernels_report_line() {
        let r = parse_core_report(LINE).unwrap();
        assert_eq!(
            r,
            CoreReport {
                core: 2,
                frames_in: 37363,
                steered_out: 14,
                arp_copies_out: 3,
                forwarded_in: 21,
                send_drops: 0,
                receive_drops: 1,
                kv_connections: 13,
                echo_connections: 5,
                halts: 812,
                device_wakes: 640,
                spurious_wakes: 7,
                calloff_busy: 4,
                calloff_cannot_arm: 0,
                calloff_work: 95,
                calloff_past_deadline: 12
            }
        );
        assert_eq!(parse_core_report(&format!("[x] {LINE}")), Some(r), "anything may come before the prefix");
        assert_eq!(parse_core_report(&LINE.replace("steered out", "steered")), None);
        assert_eq!(parse_core_report(&LINE.replace(" 3 ARP copies out,", "")), None, "the old shape");
        assert_eq!(parse_core_report(&LINE.replace(", 5 echo connections", "")), None);
        assert_eq!(
            parse_core_report(
                &LINE.replace("; sleeps called off: 4 busy, 0 cannot arm, 95 work, 12 past deadline", "")
            ),
            None,
            "4.3c's first shape"
        );
        assert_eq!(parse_core_report(&LINE[..LINE.find("; 812 halts").unwrap()]), None, "4.3b's");
        assert_eq!(parse_core_report("echo: report: 1 connections"), None);
    }

    #[test]
    fn keeps_each_cores_latest_complete_line() {
        let out = format!(
            "{}\n{}\nnoise\n{}\n{}",
            LINE.replace("13 kv", "1 kv"),
            LINE.replace("core 2", "core 0"),
            LINE,
            LINE.replace("13 kv", "99 kv")
        );
        let r = latest_reports(out.as_bytes());
        assert_eq!(r.len(), 2);
        assert_eq!(r[&2].kv_connections, 13, "an unterminated last line is still being written");
        assert_eq!(r[&0].core, 0);
    }

    /// The kernel prints the line this parser reads (same prefix and words).
    #[test]
    fn matches_the_kernels_format() {
        let echo = std::fs::read_to_string(crate::workspace_root().join("kernel/src/net/echo.rs")).unwrap();
        assert!(echo.contains(&format!("pub const NET_REPORT: &str = \"{NET_REPORT}\";")));
        for words in [
            "frames in, {} steered out, {} ARP copies out, {} forwarded in, {} send drops, {} receive",
            "drops; {} kv \
             connections, {} echo connections",
            "{} halts, {} device wakes, {} spurious wakes; sleeps called",
            "off: {} busy, {} cannot arm, {} work, {} past deadline",
        ] {
            assert!(echo.contains(words), "kernel/src/net/echo.rs no longer prints `{words}`");
        }
    }

    #[test]
    fn commands_are_resp_arrays() {
        assert_eq!(command(&["GET", "k"]), b"*2\r\n$3\r\nGET\r\n$1\r\nk\r\n");
    }
}
