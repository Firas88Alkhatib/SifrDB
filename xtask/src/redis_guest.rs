//! The Redis baseline guest of `cargo xtask bench --redis-baseline` (roadmap 4.6, ADR 0007): real Redis
//! (`redis-server` from Debian 12) in a Linux VM of the same shape as SifrDB's (`qemu::VM_SMP` CPUs, `qemu::VM_MEM`,
//! q35, the same accelerator and `-cpu`, a modern virtio-net device on the same network: QEMU user networking with a
//! host port forwarded to the guest's port 6379, or with `--net tap` the host tap device, where the guest takes
//! SifrDB's tap address 10.0.3.2 from the netplan file the preparation writes), so `bench` can run the same matrix
//! against both over the same path.
//!
//! First use (needs network access; the author approved the download):
//! 1. downloads Debian's `genericcloud` qcow2 image and `SHA512SUMS` with `curl` into `target/bench/` and checks the
//!    image's SHA-512 (a missing or bad image is downloaded again);
//! 2. boots a qcow2 overlay of it once with cloud-init's NoCloud data source served over HTTP by a thread here
//!    (`SeedServer`; QEMU's slirp reaches the host's 127.0.0.1 as 10.0.2.2): the user-data (`user_data`) installs
//!    `redis-server` (default single-threaded configuration, reachable from the forward, persistence off), installs
//!    the data-disk unit (`DATA_UNIT`, below), disables timers that would perturb measurements and cloud-init itself, prints `PREPARED_MARKER` on the
//!    serial console and powers off. The overlay becomes `target/bench/redis-guest.qcow2`, with a stamp
//!    (`redis-guest.stamp`: the base image's SHA-512 and the user-data) that later runs must match exactly to reuse
//!    it.
//!
//! Every bench boots the prepared overlay with `snapshot=on` (its writes are thrown away) and waits until Redis
//! answers PING through the forward. Serial output goes to a per-run log under `target/xtask-logs/`.
//!
//! Durable runs (`bench --wal on`, roadmap 7.4b-ii) attach a second disk: a blank raw image (`qemu::PersistentImage`,
//! fresh per run) on an NVMe controller behind a PCIe root port, as SifrDB's, in QEMU's default cache mode (writeback:
//! a guest flush reaches the host as fdatasync; never `snapshot=on` or `cache=unsafe`, which drop flushes). At every
//! boot, before redis-server, `DATA_UNIT` looks for an NVMe PCI function (class 0x010802); if there is one it formats
//! the disk (ext4), mounts it on `/var/lib/redis` (Redis's `dir`; Redis 7 refuses `CONFIG SET dir`) and writes
//! `appendonly yes` and `appendfsync always` into `DURABLE_CONF`, which `redis.conf` includes last; it prints
//! `DATA_MARKER` (or `DATA_FAILED_MARKER`) on the serial console, which `boot` checks. Without the disk it changes
//! nothing. `persistence` then reads what Redis really runs (`INFO persistence`, `CONFIG GET appendfsync`).

use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    Result, e2e,
    qemu::{self, Net, QemuOptions, Service},
    redis,
};

/// Where Debian publishes the current Debian 12 (bookworm) cloud images and their checksums.
pub const IMAGE_URL_DIR: &str = "https://cloud.debian.org/images/cloud/bookworm/latest/";
/// The image: `genericcloud` (cloud-init, a kernel without most hardware drivers but with virtio), amd64, qcow2.
pub const IMAGE_NAME: &str = "debian-12-genericcloud-amd64.qcow2";
/// The checksum list next to it (`<sha512 hex>  <file name>` per line).
const SUMS_NAME: &str = "SHA512SUMS";
/// The prepared overlay (backed by `IMAGE_NAME` in the same directory) and its stamp.
const PREPARED_NAME: &str = "redis-guest.qcow2";
const STAMP_NAME: &str = "redis-guest.stamp";
/// What the preparation prints on the serial console when every step succeeded, followed by `redis-server --version`.
pub const PREPARED_MARKER: &str = "sifrdb-bench: redis guest prepared:";
/// The script and systemd unit (installed by the preparation, run at every boot before redis-server) that put Redis's
/// data directory on a blank NVMe disk and turn AOF with `appendfsync always` on, when an NVMe device is attached
/// (`bench --wal on`); without one they leave the prepared config (persistence off).
const DATA_SCRIPT: &str = "/usr/local/sbin/sifrdb-redis-data";
const DATA_UNIT: &str = "sifrdb-redis-data.service";
/// The Redis config file the unit fills (`appendonly yes`, `appendfsync always`); empty in the prepared image, included
/// at the end of `redis.conf`, so it overrides the persistence-off lines before it.
const DURABLE_CONF: &str = "/etc/redis/sifrdb-durable.conf";
/// The unit's serial lines: the data disk is mounted and AOF configured (followed by the device), no NVMe device was
/// attached, or a step failed (followed by why).
pub const DATA_MARKER: &str = "sifrdb-bench: redis data on";
pub const DATA_NONE_MARKER: &str = "sifrdb-bench: redis data: no disk, persistence off";
pub const DATA_FAILED_MARKER: &str = "sifrdb-bench: redis data: FAILED:";
/// The preparation (boot, `apt-get update`, installing redis-server, power off) takes ~1-2 min on KVM.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Host ports tried for the forward (QEMU fails if one is taken between `free_port` and its bind).
const PORT_ATTEMPTS: usize = 3;
/// slirp's address for the host (its 127.0.0.1).
const HOST_FROM_GUEST: &str = "10.0.2.2";

/// `target/bench/`: the cached image, the prepared overlay, `latest.json`.
fn bench_dir() -> PathBuf {
    crate::target_dir().join("bench")
}

/// The SHA-512 (lower-case hex) listed for `name` in a `SHA512SUMS` text (`<hex>  <name>` or `<hex> *<name>`), if the
/// line is there and well-formed.
pub fn sha512_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim_end_matches('\r').split_once(' ')?;
        let file = file.trim_start_matches(' ');
        let file = file.strip_prefix('*').unwrap_or(file);
        (file == name && hash.len() == 128 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// The cloud-init user-data that prepares the guest (module docs). Fixed text: it is part of the stamp, so changing
/// it prepares the guest again.
pub fn user_data() -> String {
    format!(
        r#"#cloud-config
# cargo xtask bench --redis-baseline (xtask/src/redis_guest.rs): Redis for the SifrDB baseline.
package_update: true
package_upgrade: false
packages:
  - redis-server
write_files:
  - path: {DATA_SCRIPT}
    permissions: '0755'
    content: |
      #!/bin/sh
      # bench --wal on: Redis's data on the blank NVMe disk xtask attaches, with AOF and fsync always. Without an NVMe
      # device (bench --wal off) Redis keeps the prepared config: persistence off.
      set -eu
      nvme=""
      for d in /sys/bus/pci/devices/*; do
        if [ "$(cat "$d/class")" = 0x010802 ]; then nvme=yes; fi
      done
      if [ -z "$nvme" ]; then
        echo "{DATA_NONE_MARKER}" > /dev/ttyS0
        exit 0
      fi
      modprobe nvme 2>/dev/null || true
      dev=/dev/nvme0n1
      i=0
      while [ ! -b "$dev" ]; do
        i=$((i + 1))
        if [ "$i" -gt 300 ]; then
          echo "{DATA_FAILED_MARKER} no $dev after 30 s" > /dev/ttyS0
          exit 1
        fi
        sleep 0.1
      done
      if ! mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$dev" > /dev/ttyS0 2>&1 \
          || ! mount -o noatime "$dev" /var/lib/redis > /dev/ttyS0 2>&1; then
        echo "{DATA_FAILED_MARKER} mkfs or mount of $dev failed" > /dev/ttyS0
        exit 1
      fi
      chown redis:redis /var/lib/redis
      chmod 750 /var/lib/redis
      printf 'appendonly yes\nappendfsync always\n' > {DURABLE_CONF}
      echo "{DATA_MARKER} $dev (ext4), appendonly yes, appendfsync always" > /dev/ttyS0
  - path: /etc/systemd/system/{DATA_UNIT}
    content: |
      [Unit]
      Description=SifrDB bench: Redis data on the NVMe disk with AOF fsync always, if the disk is there
      Before=redis-server.service

      [Service]
      Type=oneshot
      RemainAfterExit=yes
      ExecStart={DATA_SCRIPT}

      [Install]
      WantedBy=multi-user.target
  - path: /root/sifrdb-prepare.sh
    permissions: '0755'
    content: |
      set -eu
      cat >> /etc/redis/redis.conf <<'EOF'

      # cargo xtask bench: reachable through QEMU's port forward; persistence off unless {DATA_UNIT} turns AOF on in
      # the included file (bench --wal on, a data disk attached).
      bind 0.0.0.0
      protected-mode no
      save ""
      appendonly no
      include {DURABLE_CONF}
      EOF
      : > {DURABLE_CONF}
      chmod 644 {DURABLE_CONF}
      systemctl enable redis-server
      systemctl enable {DATA_UNIT}
      # The network of later boots (netplan, rendered by systemd-networkd): DHCP for QEMU's user network, and the
      # static tap address for `bench --net tap` (no DHCP server there; redis-server does not wait for DHCP). Each
      # address is unused on the other network.
      rm -f /etc/netplan/*.yaml
      cat > /etc/netplan/90-sifrdb.yaml <<'EOF'
      network:
        version: 2
        ethernets:
          nic:
            match:
              name: "en*"
            dhcp4: true
            addresses: [{tap_ip}/{tap_prefix}]
      EOF
      chmod 600 /etc/netplan/90-sifrdb.yaml
      # Background work that would perturb measurements.
      for unit in unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer man-db.timer \
          e2scrub_all.timer fstrim.timer; do
        systemctl disable "$unit" 2>/dev/null || true
      done
      apt-get clean
      # Later boots (snapshots of this disk) skip cloud-init and its data-source search.
      touch /etc/cloud/cloud-init.disabled
      sync
      echo "{PREPARED_MARKER} $(redis-server --version)" > /dev/ttyS0
runcmd:
  - [sh, /root/sifrdb-prepare.sh]
power_state:
  mode: poweroff
  condition: true
"#,
        tap_ip = qemu::TAP_GUEST_IP,
        tap_prefix = qemu::TAP_PREFIX
    )
}

/// NoCloud's meta-data.
const META_DATA: &str = "instance-id: sifrdb-redis-bench\nlocal-hostname: redis-bench\n";

/// The files the seed server serves: `(path without the leading /, body)`.
fn seed_files() -> Vec<(&'static str, String)> {
    vec![("meta-data", META_DATA.to_owned()), ("user-data", user_data()), ("vendor-data", String::new())]
}

/// The HTTP/1.0 response to a request whose head (request line and headers) is `head`: 200 with the file for `GET` or
/// `HEAD` of a served path (a query string is ignored), 404 for another path, 405 for another method, 400 for a
/// malformed request line.
pub fn http_response(head: &str, files: &[(&str, String)]) -> Vec<u8> {
    let reply = |status: &str, body: &str, with_body: bool| {
        let mut r = format!(
            "HTTP/1.0 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        if with_body {
            r.extend_from_slice(body.as_bytes());
        }
        r
    };
    let line = head.lines().next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return reply("400 Bad Request", "bad request\n", true);
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return reply("400 Bad Request", "bad request\n", true);
    }
    if method != "GET" && method != "HEAD" {
        return reply("405 Method Not Allowed", "method not allowed\n", true);
    }
    let path = target[1..].split('?').next().unwrap_or_default();
    match files.iter().find(|(name, _)| *name == path) {
        Some((_, body)) => reply("200 OK", body, method == "GET"),
        None => reply("404 Not Found", "not found\n", method == "GET"),
    }
}

/// The NoCloud seed server: a thread answering HTTP on 127.0.0.1 until dropped. Logs each request line.
struct SeedServer {
    port: u16,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SeedServer {
    fn start() -> Result<SeedServer> {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("binding the seed server: {e}"))?;
        let port = listener.local_addr().map_err(|e| format!("seed server address: {e}"))?.port();
        listener.set_nonblocking(true).map_err(|e| format!("seed server: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let files = seed_files();
        let thread = {
            let (stop, requests) = (Arc::clone(&stop), Arc::clone(&requests));
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => serve_one(stream, &files, |line| {
                            requests.lock().unwrap_or_else(|p| p.into_inner()).push(line);
                        }),
                        Err(_) => thread::sleep(Duration::from_millis(20)),
                    }
                }
            })
        };
        Ok(SeedServer { port, stop, requests, thread: Some(thread) })
    }

    /// The request lines served so far (for an error message).
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl Drop for SeedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Reads one request head (up to 16 KiB, 5 s) and answers it. Its request line, if one came, goes to `record` before
/// the answer is written, so a client that has read the whole answer also sees its request recorded.
fn serve_one(mut stream: TcpStream, files: &[(&str, String)], record: impl FnOnce(String)) {
    if stream.set_nonblocking(false).is_err() || stream.set_read_timeout(Some(Duration::from_secs(5))).is_err() {
        return;
    }
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !qemu::contains(&head, b"\r\n\r\n") && head.len() < 16 * 1024 {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    if let Some(line) = head.lines().next() {
        record(line.to_owned());
    }
    let _ = stream.write_all(&http_response(&head, files));
}

/// Fails clearly if `tool --version` does not run.
fn need_tool(tool: &str, why: &str) -> Result<()> {
    match Command::new(tool).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status() {
        Ok(s) if s.success() => Ok(()),
        _ => Err(format!("`{tool}` not found: {why}").into()),
    }
}

/// Downloads `url` to `dest` (through a per-process `.part` file, renamed when complete), with curl's progress bar.
fn download(url: &str, dest: &Path) -> Result<()> {
    let part = dest.with_extension(format!("part.{}", process::id()));
    println!("bench: downloading {url}");
    let status = Command::new("curl")
        .args(["-fL", "--retry", "3", "--connect-timeout", "30", "--progress-bar", "-o"])
        .arg(&part)
        .arg(url)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("running curl: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err(format!("downloading {url} failed ({status})").into());
    }
    fs::rename(&part, dest).map_err(|e| format!("renaming {} to {}: {e}", part.display(), dest.display()).into())
}

/// `sha512sum <path>`'s hash.
fn sha512_of(path: &Path) -> Result<String> {
    let out = Command::new("sha512sum").arg(path).output().map_err(|e| format!("running sha512sum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(h) if out.status.success() && h.len() == 128 => Ok(h.to_ascii_lowercase()),
        _ => Err(format!("sha512sum {}: {}", path.display(), String::from_utf8_lossy(&out.stderr).trim()).into()),
    }
}

/// The base image in `dir`, downloaded if missing or not matching `SHA512SUMS` (fetched again once if a fresh image
/// does not match: `latest` moved on). Returns its SHA-512.
fn ensure_base(dir: &Path) -> Result<String> {
    need_tool("curl", "`bench --redis-baseline` downloads the Debian cloud image with it")?;
    need_tool("sha512sum", "`bench --redis-baseline` checks the Debian cloud image with it (coreutils)")?;
    let (image, sums) = (dir.join(IMAGE_NAME), dir.join(SUMS_NAME));
    for fresh_sums in [false, true] {
        if fresh_sums || !sums.is_file() {
            download(&format!("{IMAGE_URL_DIR}{SUMS_NAME}"), &sums)?;
        }
        let text = fs::read_to_string(&sums).map_err(|e| format!("reading {}: {e}", sums.display()))?;
        let want = sha512_for(&text, IMAGE_NAME)
            .ok_or_else(|| format!("{} lists no SHA-512 for {IMAGE_NAME}", sums.display()))?;
        if image.is_file() {
            if sha512_of(&image)? == want {
                return Ok(want);
            }
            println!("bench: {} does not match {SUMS_NAME}", image.display());
        }
        download(&format!("{IMAGE_URL_DIR}{IMAGE_NAME}"), &image)?;
        if sha512_of(&image)? == want {
            return Ok(want);
        }
        println!("bench: the downloaded {IMAGE_NAME} does not match {SUMS_NAME}; fetching {SUMS_NAME} again");
    }
    let _ = fs::remove_file(&image);
    Err(format!("{IMAGE_NAME} from {IMAGE_URL_DIR} does not match its {SUMS_NAME}").into())
}

/// The stamp a prepared overlay of the base image with SHA-512 `sha` carries.
fn stamp(sha: &str) -> String {
    format!("{sha}\n{}", user_data())
}

/// What the Redis guest ran on, for the JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestImage {
    pub sha512: String,
}

/// Makes sure `target/bench/redis-guest.qcow2` is prepared (module docs) and returns the base image it was made from.
/// A stamp that matches exactly (same base image, same user-data) skips everything.
pub fn ensure_prepared() -> Result<GuestImage> {
    let dir = bench_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let (prepared, stamp_path) = (dir.join(PREPARED_NAME), dir.join(STAMP_NAME));
    if prepared.is_file() && dir.join(IMAGE_NAME).is_file() {
        let old = fs::read_to_string(&stamp_path).unwrap_or_default();
        if let Some((sha, _)) = old.split_once('\n')
            && old == stamp(sha)
        {
            println!("bench: using the prepared Redis guest {}", prepared.display());
            return Ok(GuestImage { sha512: sha.to_owned() });
        }
    }
    need_tool("qemu-img", "`bench --redis-baseline` makes the Redis guest's disk overlay with it (QEMU's tools)")?;
    let sha = ensure_base(&dir)?;
    prepare(&dir, &sha)?;
    Ok(GuestImage { sha512: sha })
}

/// Boots a fresh overlay of the base image with the seed server until it powers off, and keeps it if the serial log
/// has `PREPARED_MARKER`.
fn prepare(dir: &Path, sha: &str) -> Result<()> {
    let (prepared, stamp_path) = (dir.join(PREPARED_NAME), dir.join(STAMP_NAME));
    let _ = fs::remove_file(&stamp_path);
    let part = dir.join(format!("{PREPARED_NAME}.part.{}", process::id()));
    let _ = fs::remove_file(&part);
    // The backing file is named relative to the overlay (both in `dir`), so the directory can move.
    let out = Command::new("qemu-img")
        .current_dir(dir)
        .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b", IMAGE_NAME])
        .arg(&part)
        .output()
        .map_err(|e| format!("running qemu-img: {e}"))?;
    if !out.status.success() {
        return Err(format!("qemu-img create: {}", String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    let seed = SeedServer::start()?;
    let log = serial_log("redis-guest-prepare")?;
    let smbios = format!("type=1,serial=ds=nocloud-net;s=http://{HOST_FROM_GUEST}:{}/", seed.port);
    let cmd = guest_command(&part, false, None, (&qemu::netdev(None, None), USER_DEVICE), Some(&smbios), &log)?;
    println!(
        "bench: preparing the Redis guest (boot, apt-get install redis-server, power off; ~2 min on KVM, at most {} \
         min); serial log: {}",
        PREPARE_TIMEOUT.as_secs() / 60,
        log.display()
    );
    let start = Instant::now();
    let mut service = qemu::spawn_command(&cmd, PREPARE_TIMEOUT + Duration::from_secs(30))?;
    let exited = loop {
        if let Some(code) = service.exited() {
            break Some(code);
        }
        if start.elapsed() >= PREPARE_TIMEOUT {
            break None;
        }
        thread::sleep(Duration::from_millis(200));
    };
    let qemu_output = service.stop();
    let serial = String::from_utf8_lossy(&fs::read(&log).unwrap_or_default()).into_owned();
    let marker_line = serial.lines().find(|l| l.contains(PREPARED_MARKER)).map(str::to_owned);
    match (exited, marker_line) {
        (Some(Some(0)), Some(line)) => {
            fs::rename(&part, &prepared)
                .map_err(|e| format!("renaming {} to {}: {e}", part.display(), prepared.display()))?;
            fs::write(&stamp_path, stamp(sha)).map_err(|e| format!("writing {}: {e}", stamp_path.display()))?;
            let _ = fs::remove_file(&log);
            println!("bench: Redis guest prepared in {:.0} s: {}", start.elapsed().as_secs_f64(), line.trim());
            Ok(())
        }
        (exited, _) => {
            let _ = fs::remove_file(&part);
            let what = match exited {
                None => format!("did not power off within {} min", PREPARE_TIMEOUT.as_secs() / 60),
                Some(code) => format!("powered off (QEMU status {code:?}) without `{PREPARED_MARKER}`"),
            };
            let (tail, _) = crate::output::tail(&serial, 30);
            Err(format!(
                "preparing the Redis guest failed: it {what}. Seed requests served: {:?}. QEMU: {}. Last serial \
                 lines (all in {}):\n{tail}",
                seed.requests(),
                String::from_utf8_lossy(&qemu_output).trim(),
                log.display()
            )
            .into())
        }
    }
}

/// A fresh per-run serial log path under `target/xtask-logs/` (per process: concurrent runs never share one).
fn serial_log(name: &str) -> Result<PathBuf> {
    let dir = crate::target_dir().join("xtask-logs");
    fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let path = dir.join(format!("{name}.{}.log", process::id()));
    let _ = fs::remove_file(&path);
    Ok(path)
}

/// The NIC on the user network (as SifrDB's, `qemu::qemu_args`).
const USER_DEVICE: &str = "virtio-net-pci,netdev=n0,disable-legacy=on";

/// The QEMU arguments of the data disk at `image` (module docs): raw, QEMU's default cache mode, on an NVMe controller
/// behind a PCIe root port, as SifrDB's disk (`qemu::qemu_args`).
pub fn data_disk_args(image: &Path) -> Vec<String> {
    vec![
        "-drive".to_owned(),
        format!("if=none,id=data0,format=raw,file={}", image.display()),
        "-device".to_owned(),
        "pcie-root-port,id=rp1,bus=pcie.0,chassis=2,slot=2".to_owned(),
        "-device".to_owned(),
        "nvme,serial=redisdata,drive=data0,bus=rp1".to_owned(),
    ]
}

/// The guest's QEMU command: SifrDB's VM shape (CPUs, memory, machine, accelerator and `-cpu`, NIC model), with the
/// disk on virtio-blk (`snapshot`: writes discarded), the data disk at `data` if any (`data_disk_args`), and the serial
/// console in `log`.
fn guest_command(
    disk: &Path,
    snapshot: bool,
    data: Option<&Path>,
    (netdev, device): (&str, &str),
    smbios: Option<&str>,
    log: &Path,
) -> Result<Command> {
    let (accel, cpu) = qemu::accel_and_cpu(QemuOptions::default())?;
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args(["-machine", "q35", "-m", qemu::VM_MEM, "-smp", &qemu::VM_SMP.to_string()])
        .args(["-accel", accel, "-cpu", &cpu])
        .args(["-display", "none", "-monitor", "none", "-no-reboot"])
        .arg("-serial")
        .arg(format!("file:{}", log.display()))
        .arg("-drive")
        .arg(format!("if=virtio,format=qcow2,snapshot={},file={}", if snapshot { "on" } else { "off" }, disk.display()))
        .args(["-netdev", netdev, "-device", device]);
    if let Some(image) = data {
        cmd.args(data_disk_args(image));
    }
    if let Some(smbios) = smbios {
        cmd.args(["-smbios", smbios]);
    }
    Ok(cmd)
}

/// Whether a Redis server answers PING at `addr` within a second or two.
fn pings(addr: SocketAddr) -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    if s.write_all(&redis::resp(&[b"PING"])).is_err() {
        return false;
    }
    let mut buf = [0u8; 7];
    s.read_exact(&mut buf).is_ok() && &buf == b"+PONG\r\n"
}

/// The running guest: QEMU, where its Redis server is (a forwarded host port, or the guest's tap address), the serial
/// log, and with `Net::Tap` the tap device's lease (released with the guest).
pub struct Guest {
    pub service: Service,
    pub addr: SocketAddr,
    pub log: PathBuf,
    _tap: Option<qemu::TapLease>,
}

/// Boots the prepared guest (`ensure_prepared` first) on `net` (`Net::User`: with a free host port forwarded to its
/// Redis server; `Net::Tap`: on the host tap device, at `qemu::TAP_GUEST_IP`, which the prepared netplan gives it)
/// until it answers PING (at most `boot_timeout`); QEMU ends after `lifetime` at the latest. `data`: the data disk's
/// image (module docs), whose mount the serial log must then confirm (`data_disk_state`).
pub fn boot(net: Net, boot_timeout: Duration, lifetime: Duration, data: Option<&Path>) -> Result<Guest> {
    let disk = bench_dir().join(PREPARED_NAME);
    let log = serial_log("redis-guest")?;
    for attempt in 1..=PORT_ATTEMPTS {
        let _ = fs::remove_file(&log);
        let (netdev, device, addr, tap) = match net {
            Net::User => {
                let port = e2e::free_port()?;
                (
                    qemu::netdev(None, Some(port)),
                    USER_DEVICE.to_owned(),
                    SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                    None,
                )
            }
            // The same multiqueue NIC as SifrDB's (Linux's virtio-net uses one queue pair per vCPU).
            Net::Tap => {
                let tap = qemu::claim_tap()?;
                (qemu::tap_netdev(qemu::vhost_usable()), qemu::tap_device(), crate::bench::tap_redis_addr(), Some(tap))
            }
        };
        let cmd = guest_command(&disk, true, data, (&netdev, &device), None, &log)?;
        let mut service = qemu::spawn_command(&cmd, lifetime)?;
        let deadline = Instant::now() + boot_timeout;
        loop {
            if pings(addr) {
                let guest = Guest { service, addr, log, _tap: tap };
                if data.is_some() {
                    // The unit runs before redis-server, so its line is in the log once Redis answers.
                    let serial = String::from_utf8_lossy(&fs::read(&guest.log).unwrap_or_default()).into_owned();
                    if let Err(e) = data_disk_state(&serial) {
                        let _ = guest.service.stop();
                        let (tail, _) = crate::output::tail(&serial, 30);
                        return Err(format!(
                            "the Redis guest's data disk: {e}; last serial lines (all in {}):\n{tail}",
                            guest.log.display()
                        )
                        .into());
                    }
                }
                return Ok(guest);
            }
            if let Some(code) = service.exited() {
                let output = service.stop();
                if net == Net::User && e2e::forward_failed(&output) && attempt < PORT_ATTEMPTS {
                    break;
                }
                let hint = qemu::tap_failure_hint(&output).filter(|_| net == Net::Tap);
                return Err(format!(
                    "the Redis guest's QEMU exited (status {code:?}): {}; serial log {}{}",
                    String::from_utf8_lossy(&output).trim(),
                    log.display(),
                    hint.map_or(String::new(), |h| format!("; {h}"))
                )
                .into());
            }
            if Instant::now() >= deadline {
                let _ = service.stop();
                let serial = String::from_utf8_lossy(&fs::read(&log).unwrap_or_default()).into_owned();
                let (tail, _) = crate::output::tail(&serial, 20);
                return Err(format!(
                    "the Redis guest did not answer PING at {addr} within {} s (`--timeout`); last serial lines (all \
                     in {}):\n{tail}",
                    boot_timeout.as_secs(),
                    log.display()
                )
                .into());
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
    Err("no host port could be forwarded to the Redis guest".into())
}

/// What the data-disk unit's serial lines say (module docs): `Ok` with its line (device, AOF settings) once the disk is
/// mounted and AOF configured; an error if it failed, saw no NVMe device, or printed nothing.
pub fn data_disk_state(serial: &str) -> std::result::Result<String, String> {
    for line in serial.lines() {
        if let Some(why) = line.split_once(DATA_FAILED_MARKER).map(|(_, why)| why) {
            return Err(format!("the unit failed:{why}"));
        }
        if line.contains(DATA_NONE_MARKER) {
            return Err("the guest saw no NVMe device".to_owned());
        }
        if let Some(i) = line.find(DATA_MARKER) {
            return Ok(line[i..].trim().to_owned());
        }
    }
    Err(format!("no `{DATA_MARKER}` line on the serial console"))
}

/// The `persistence` the bench records for Redis, from `INFO persistence`'s `aof_enabled` and `CONFIG GET
/// appendfsync`: `aof-always`, `aof-everysec`, ... with AOF on, `none` with it off (the config's `save ""` turns RDB
/// snapshots off in both).
pub fn persistence_of(aof_enabled: &str, appendfsync: &str) -> String {
    if aof_enabled.trim() == "1" { format!("aof-{}", appendfsync.trim()) } else { "none".to_owned() }
}

/// The persistence Redis at `addr` really runs (`persistence_of`).
pub fn persistence(addr: SocketAddr) -> Result<String> {
    let info = info(addr, "persistence")?;
    let aof = info_field(&info, "aof_enabled").ok_or("INFO persistence has no `aof_enabled`")?;
    let fsync = config_get(addr, "appendfsync")?;
    Ok(persistence_of(aof, &fsync))
}

/// The value of `field` in an `INFO` reply's text (`field:value` lines).
pub fn info_field<'a>(info: &'a str, field: &str) -> Option<&'a str> {
    info.lines().find_map(|l| l.trim_end_matches('\r').strip_prefix(field)?.strip_prefix(':'))
}

/// `INFO <section>` from the server at `addr`: its text.
pub fn info(addr: SocketAddr, section: &str) -> Result<String> {
    request(addr, &[b"INFO", section.as_bytes()], bulk_reply)
}

/// `CONFIG GET <name>` from the server at `addr`: the value.
pub fn config_get(addr: SocketAddr, name: &str) -> Result<String> {
    let pair = request(addr, &[b"CONFIG", b"GET", name.as_bytes()], bulk_array_reply)?;
    match pair.as_slice() {
        [n, v] if n == name => Ok(v.clone()),
        _ => Err(format!("CONFIG GET {name}: unexpected reply {pair:?}").into()),
    }
}

/// Sends one command to `addr` and reads until `parse` has its whole reply.
fn request<T>(
    addr: SocketAddr,
    args: &[&[u8]],
    parse: fn(&[u8]) -> std::result::Result<Option<T>, String>,
) -> Result<T> {
    let what = String::from_utf8_lossy(args[0]).into_owned();
    let mut s = redis::connect(addr)?;
    s.write_all(&redis::resp(args)).map_err(|e| format!("{what}: {e}"))?;
    let mut reply = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(v) = parse(&reply).map_err(|e| format!("{what}: {e}"))? {
            return Ok(v);
        }
        match s.read(&mut buf) {
            Ok(0) => return Err(format!("{what}: connection closed").into()),
            Ok(n) => reply.extend_from_slice(&buf[..n]),
            Err(e) => return Err(format!("{what}: {e}").into()),
        }
    }
}

/// A complete RESP array of bulk strings (`CONFIG GET`'s reply): its texts, `None` if more bytes are needed; an error
/// for another reply.
pub fn bulk_array_reply(reply: &[u8]) -> std::result::Result<Option<Vec<String>>, String> {
    let Some(end) = reply.windows(2).position(|w| w == b"\r\n") else { return Ok(None) };
    let header = String::from_utf8_lossy(&reply[..end]);
    let n: usize = header
        .strip_prefix('*')
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("not an array reply: {header:?}"))?;
    let mut rest = &reply[end + 2..];
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let Some(end) = rest.windows(2).position(|w| w == b"\r\n") else { return Ok(None) };
        let header = String::from_utf8_lossy(&rest[..end]);
        let len: usize = header
            .strip_prefix('$')
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| format!("not a bulk string in an array: {header:?}"))?;
        let body = &rest[end + 2..];
        if body.len() < len + 2 {
            return Ok(None);
        }
        out.push(String::from_utf8_lossy(&body[..len]).into_owned());
        rest = &body[len + 2..];
    }
    Ok(Some(out))
}

/// A complete RESP bulk string reply's text, `None` if more bytes are needed; an error for another reply.
pub fn bulk_reply(reply: &[u8]) -> std::result::Result<Option<String>, String> {
    let Some(end) = reply.windows(2).position(|w| w == b"\r\n") else { return Ok(None) };
    let header = String::from_utf8_lossy(&reply[..end]);
    let len: usize = header
        .strip_prefix('$')
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("not a bulk string reply: {header:?}"))?;
    let body = &reply[end + 2..];
    if body.len() < len + 2 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&body[..len]).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\
                        0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn checksum_lines_are_found_by_exact_name() {
        let other = HASH.replace('0', "f");
        let sums = format!(
            "{other}  debian-12-genericcloud-amd64.json\n{other}  {IMAGE_NAME}.tar.xz\n{}  {IMAGE_NAME}\r\n",
            HASH.to_ascii_uppercase()
        );
        assert_eq!(sha512_for(&sums, IMAGE_NAME).as_deref(), Some(HASH));
        // Binary-mode marker and a single space.
        assert_eq!(sha512_for(&format!("{HASH} *{IMAGE_NAME}\n"), IMAGE_NAME).as_deref(), Some(HASH));
        assert_eq!(sha512_for(&sums, "missing.qcow2"), None);
        // A short or non-hex hash is not taken.
        assert_eq!(sha512_for(&format!("{}  {IMAGE_NAME}\n", &HASH[1..]), IMAGE_NAME), None);
        assert_eq!(sha512_for(&format!("{}g  {IMAGE_NAME}\n", &HASH[1..]), IMAGE_NAME), None);
        assert_eq!(sha512_for("", IMAGE_NAME), None);
    }

    #[test]
    fn user_data_installs_and_configures_redis_then_powers_off() {
        let u = user_data();
        assert!(u.starts_with("#cloud-config\n"), "{u}");
        assert!(!u.contains('\t'), "YAML forbids tabs");
        for want in [
            "packages:\n  - redis-server\n",
            "      bind 0.0.0.0\n",
            "      protected-mode no\n",
            "      save \"\"\n",
            "      appendonly no\n",
            "systemctl enable redis-server",
            "unattended-upgrades.service",
            "touch /etc/cloud/cloud-init.disabled",
            "runcmd:\n  - [sh, /root/sifrdb-prepare.sh]\n",
            "power_state:\n  mode: poweroff\n",
            "rm -f /etc/netplan/*.yaml\n",
            "      cat > /etc/netplan/90-sifrdb.yaml <<'EOF'\n      network:\n        version: 2\n",
            "            match:\n              name: \"en*\"\n            dhcp4: true\n",
            "            addresses: [10.0.3.2/24]\n      EOF\n",
        ] {
            assert!(u.contains(want), "user-data lacks {want:?}:\n{u}");
        }
        // The marker is printed last, after `set -eu`, so it only appears if every step succeeded.
        let script = u.split("path: /root/sifrdb-prepare.sh\n").nth(1).unwrap().split("content: |\n").nth(1).unwrap();
        assert!(script.starts_with("      set -eu\n"));
        let marker = script.find(PREPARED_MARKER).unwrap();
        assert!(
            script.find("systemctl enable").unwrap() < marker && script.find("cloud-init.disabled").unwrap() < marker
        );
        // No io-threads: Redis's default single-threaded configuration.
        assert!(!u.contains("io-threads"));
        // The stamp changes with the user-data and the base image.
        assert_ne!(stamp("a"), stamp("b"));
        assert!(stamp("a").starts_with("a\n#cloud-config"));
    }

    /// The data-disk unit (`bench --wal on`): installed and enabled, ordered before redis-server, and its script
    /// formats and mounts the NVMe disk on Redis's dir before turning AOF with fsync always on, only with an NVMe
    /// device present.
    #[test]
    fn user_data_installs_the_data_disk_unit() {
        let u = user_data();
        for want in [
            "  - path: /usr/local/sbin/sifrdb-redis-data\n    permissions: '0755'\n    content: |\n      #!/bin/sh\n",
            "  - path: /etc/systemd/system/sifrdb-redis-data.service\n",
            "      Before=redis-server.service\n",
            "      Type=oneshot\n",
            "      ExecStart=/usr/local/sbin/sifrdb-redis-data\n",
            "      WantedBy=multi-user.target\n",
            "      include /etc/redis/sifrdb-durable.conf\n      EOF\n",
            "      : > /etc/redis/sifrdb-durable.conf\n",
            "systemctl enable sifrdb-redis-data.service\n",
            "= 0x010802 ]",
            "mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 \"$dev\"",
            "mount -o noatime \"$dev\" /var/lib/redis",
            "chown redis:redis /var/lib/redis\n",
            "printf 'appendonly yes\\nappendfsync always\\n' > /etc/redis/sifrdb-durable.conf\n",
        ] {
            assert!(u.contains(want), "user-data lacks {want:?}:\n{u}");
        }
        // The include comes after the persistence-off lines, so the durable file overrides them.
        assert!(u.find("      appendonly no\n").unwrap() < u.find("      include /etc/redis/").unwrap());
        let script = u.split("#!/bin/sh\n").nth(1).unwrap().split("  - path:").next().unwrap();
        assert!(script.contains("      set -eu\n"));
        // Without an NVMe device: nothing changes. With one: mount first, then AOF, then the success line.
        let (none, mount, aof, done) = (
            script.find(DATA_NONE_MARKER).unwrap(),
            script.find("mount -o").unwrap(),
            script.find("appendfsync always").unwrap(),
            script.find(DATA_MARKER).unwrap(),
        );
        assert!(none < mount && mount < aof && aof < done, "{script}");
        assert!(script[..none].contains("if [ -z \"$nvme\" ]"), "{script}");
        assert!(script.matches(DATA_FAILED_MARKER).count() >= 2, "{script}");
        // The data-disk unit is part of the stamp, so changing it prepares the guest again.
        assert!(stamp("a").contains("sifrdb-redis-data"));
    }

    #[test]
    fn the_data_disk_is_nvme_behind_a_root_port_with_host_flushes() {
        let args = data_disk_args(Path::new("/t/r.img")).join(" ");
        assert_eq!(
            args,
            "-drive if=none,id=data0,format=raw,file=/t/r.img \
             -device pcie-root-port,id=rp1,bus=pcie.0,chassis=2,slot=2 \
             -device nvme,serial=redisdata,drive=data0,bus=rp1"
        );
        // A flush must reach the host: no snapshot, no cache mode that drops flushes.
        assert!(!args.contains("snapshot") && !args.contains("cache="));
        let log = Path::new("/t/s.log");
        let cmd =
            guest_command(Path::new("/t/g.qcow2"), true, Some(Path::new("/t/r.img")), ("user,id=n0", "nic"), None, log)
                .unwrap();
        let line: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let line = line.join(" ");
        assert!(line.contains("if=virtio,format=qcow2,snapshot=on,file=/t/g.qcow2"), "{line}");
        assert!(line.ends_with(&args), "{line}");
        let without = guest_command(Path::new("/t/g.qcow2"), true, None, ("user,id=n0", "nic"), None, log).unwrap();
        assert!(!without.get_args().any(|a| a.to_string_lossy().contains("data0")));
    }

    #[test]
    fn the_data_disk_state_comes_from_the_serial_log() {
        let ok = format!("boot\n[  3.1] x\n{DATA_MARKER} /dev/nvme0n1 (ext4), appendonly yes, appendfsync always\r\n");
        assert_eq!(
            data_disk_state(&ok).unwrap(),
            format!("{DATA_MARKER} /dev/nvme0n1 (ext4), appendonly yes, appendfsync always")
        );
        let failed = format!("x\n{DATA_FAILED_MARKER} no /dev/nvme0n1 after 30 s\n");
        assert!(data_disk_state(&failed).unwrap_err().contains("no /dev/nvme0n1 after 30 s"));
        assert!(data_disk_state(&format!("{DATA_NONE_MARKER}\n")).unwrap_err().contains("no NVMe device"));
        assert!(data_disk_state("").unwrap_err().contains("no `"));
    }

    #[test]
    fn persistence_is_read_from_info_and_config() {
        assert_eq!(persistence_of("1", "always"), "aof-always");
        assert_eq!(persistence_of("1\r", "everysec"), "aof-everysec");
        assert_eq!(persistence_of("0", "always"), "none");
        let reply = b"*2\r\n$11\r\nappendfsync\r\n$6\r\nalways\r\n";
        assert_eq!(bulk_array_reply(reply).unwrap(), Some(vec!["appendfsync".to_owned(), "always".to_owned()]));
        for cut in 0..reply.len() {
            assert_eq!(bulk_array_reply(&reply[..cut]).unwrap(), None, "{cut}");
        }
        assert_eq!(bulk_array_reply(b"*0\r\n").unwrap(), Some(vec![]));
        assert!(bulk_array_reply(b"-ERR unknown\r\n").unwrap_err().contains("not an array"));
        assert!(bulk_array_reply(b"*1\r\n:1\r\n").unwrap_err().contains("not a bulk string"));
    }

    fn body(response: &[u8]) -> (String, String) {
        let text = String::from_utf8_lossy(response).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_owned(), body.to_owned())
    }

    #[test]
    fn the_seed_server_routes_requests() {
        let files = seed_files();
        let (status, b) = body(&http_response("GET /user-data HTTP/1.1\r\nHost: 10.0.2.2\r\n\r\n", &files));
        assert_eq!((status.as_str(), b), ("HTTP/1.0 200 OK", user_data()));
        let r = http_response("GET /meta-data?x=1 HTTP/1.0\r\n\r\n", &files);
        assert_eq!(body(&r).1, META_DATA);
        assert!(String::from_utf8_lossy(&r).contains(&format!("Content-Length: {}\r\n", META_DATA.len())));
        assert_eq!(
            body(&http_response("GET /vendor-data HTTP/1.1\r\n\r\n", &files)),
            ("HTTP/1.0 200 OK".into(), "".into())
        );
        // HEAD: the headers only, with the GET body's length.
        let head = http_response("HEAD /user-data HTTP/1.1\r\n\r\n", &files);
        assert_eq!(body(&head).1, "");
        assert!(String::from_utf8_lossy(&head).contains(&format!("Content-Length: {}\r\n", user_data().len())));
        assert_eq!(body(&http_response("GET /network-config HTTP/1.1\r\n\r\n", &files)).0, "HTTP/1.0 404 Not Found");
        assert_eq!(body(&http_response("GET / HTTP/1.1\r\n\r\n", &files)).0, "HTTP/1.0 404 Not Found");
        assert_eq!(
            body(&http_response("POST /user-data HTTP/1.1\r\n\r\n", &files)).0,
            "HTTP/1.0 405 Method Not Allowed"
        );
        for bad in ["", "GET\r\n\r\n", "GET /user-data\r\n\r\n", "GET user-data HTTP/1.1\r\n", "GET /a b HTTP/1.1\r\n"]
        {
            assert_eq!(body(&http_response(bad, &files)).0, "HTTP/1.0 400 Bad Request", "{bad:?}");
        }
    }

    #[test]
    fn the_seed_server_answers_over_tcp() {
        let server = SeedServer::start().unwrap();
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port)).unwrap();
        s.write_all(b"GET /meta-data HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut reply = Vec::new();
        s.read_to_end(&mut reply).unwrap();
        assert_eq!(body(&reply).1, META_DATA);
        assert_eq!(server.requests(), ["GET /meta-data HTTP/1.1"]);
    }

    #[test]
    fn info_replies_are_parsed() {
        let text = "# Server\r\nredis_version:7.0.15\r\nos:Linux 6.1.0-28-cloud-amd64 x86_64\r\n";
        assert_eq!(info_field(text, "redis_version"), Some("7.0.15"));
        assert_eq!(info_field(text, "os"), Some("Linux 6.1.0-28-cloud-amd64 x86_64"));
        assert_eq!(info_field(text, "redis"), None);
        let reply = format!("${}\r\n{text}\r\n", text.len());
        assert_eq!(bulk_reply(reply.as_bytes()).unwrap().as_deref(), Some(text));
        assert_eq!(bulk_reply(&reply.as_bytes()[..reply.len() - 1]).unwrap(), None);
        assert_eq!(bulk_reply(b"$12").unwrap(), None);
        assert!(bulk_reply(b"-ERR unknown\r\n").unwrap_err().contains("not a bulk string"));
    }
}
