//! Boots a UEFI image in QEMU, headless, with OVMF firmware, and decodes how the run ended.

use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    process::{self, Command, ExitCode, ExitStatus, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ovmf_prebuilt::{Arch, FileType, Prebuilt, Source};

use crate::{Result, target_dir};

/// How a QEMU run ended, decoded from its exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The kernel wrote `QemuExitCode::Success` (0x10) to isa-debug-exit.
    Success,
    /// The kernel wrote `QemuExitCode::Failed` (0x11) to isa-debug-exit.
    Failed,
    /// QEMU ended without the kernel reporting: the user quit or a triple fault with `-no-reboot` (both exit 0), a QEMU
    /// error, or a signal (`None`).
    NoReport(Option<i32>),
}

impl Outcome {
    /// The only place the isa-debug-exit encoding is decoded: QEMU exits with `(value << 1) | 1`.
    pub fn from_status(status: ExitStatus) -> Self {
        match status.code() {
            Some(33) => Outcome::Success, // (0x10 << 1) | 1
            Some(35) => Outcome::Failed,  // (0x11 << 1) | 1
            code => Outcome::NoReport(code),
        }
    }
}

/// Result of one headless test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRun {
    Finished(Outcome),
    TimedOut,
}

/// How to configure the virtual machine (beyond the fixed shape: q35, 4 GiB, 4 CPUs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QemuOptions {
    /// Hide x2APIC from the guest (`-cpu ...,-x2apic`), so the kernel uses xAPIC MMIO (and its IPI path).
    pub no_x2apic: bool,
    /// Forward this host port on 127.0.0.1 to the guest's TCP port `GUEST_ECHO_PORT` (`e2e`).
    pub hostfwd: Option<u16>,
    /// Forward this host port on 127.0.0.1 to the guest's Redis port `GUEST_REDIS_PORT` (`e2e`, `run --redis`).
    /// Both forwards are for `Net::User` only.
    pub redis_fwd: Option<u16>,
    /// The network backend of the guest's virtio-net device.
    pub net: Net,
    /// `Net::User` only: the virtio-net device with `mq=on`. QEMU then offers `CTRL_VQ | MQ` with
    /// `max_virtqueue_pairs` 1 (slirp has one queue), so the control queue and `MQ_VQ_PAIRS_SET` run without the tap
    /// (the `virtio_net_mq` test binary: `qemu_test::test_options`).
    pub user_mq: bool,
    /// The durability switch passed to the kernel (`--wal`; fw_cfg `WAL_FW_CFG`).
    pub wal: Wal,
    /// The memtable size in MiB at which a core freezes its store and flushes it (`--memtable`; fw_cfg
    /// `MEMTABLE_FW_CFG`; `None`: the kernel's default).
    pub memtable: Option<u32>,
    /// The block cache budget per core in MiB, 0 for none (`--cache`; fw_cfg `CACHE_FW_CFG`; `None`: the kernel's
    /// default).
    pub cache: Option<u32>,
    /// Which NVMe image backs the controller.
    pub disk: NvmeDisk,
}

/// The key-value service's durability (`--wal`, roadmap 6.2): the kernel reads it from the fw_cfg file `WAL_FW_CFG`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wal {
    /// Every write is acknowledged only once its write-ahead log record is durable.
    #[default]
    On,
    /// No log: the service as before 6.2 (writes are lost at a restart; `bench`'s mode, like its Redis baseline).
    Off,
}

impl Wal {
    /// `--wal`'s value.
    pub fn parse(value: &str) -> std::result::Result<Wal, String> {
        match value {
            "on" => Ok(Wal::On),
            "off" => Ok(Wal::Off),
            other => Err(format!("`--wal` must be `on` or `off`, got `{other}`")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Wal::On => "on",
            Wal::Off => "off",
        }
    }
}

/// fw_cfg file with the durability switch (`kernel/src/kv/wal.rs`, `WAL_FILE`).
pub const WAL_FW_CFG: &str = "opt/sifrdb/wal";

/// fw_cfg file with the memtable size in MiB (`kernel/src/kv/lsm.rs`, `MEMTABLE_FILE`).
pub const MEMTABLE_FW_CFG: &str = "opt/sifrdb/memtable";
/// The largest `--memtable` the kernel accepts, in MiB.
pub const MAX_MEMTABLE_MIB: u32 = 1024;

/// `--memtable`'s value: MiB in `1..=MAX_MEMTABLE_MIB`.
pub fn parse_memtable(value: &str) -> std::result::Result<u32, String> {
    value
        .parse()
        .ok()
        .filter(|m| (1..=MAX_MEMTABLE_MIB).contains(m))
        .ok_or_else(|| format!("`--memtable` needs MiB in 1-{MAX_MEMTABLE_MIB}, got `{value}`"))
}

/// fw_cfg file with the block cache budget per core in MiB (`kernel/src/kv/lsm.rs`, `CACHE_FILE`).
pub const CACHE_FW_CFG: &str = "opt/sifrdb/cache";
/// The largest `--cache` the kernel accepts, in MiB (`CACHE_MAX_MIB`).
pub const MAX_CACHE_MIB: u32 = 1024;

/// `--cache`'s value: MiB in `0..=MAX_CACHE_MIB` (0: no cache).
pub fn parse_cache(value: &str) -> std::result::Result<u32, String> {
    value
        .parse()
        .ok()
        .filter(|m| *m <= MAX_CACHE_MIB)
        .ok_or_else(|| format!("`--cache` needs MiB in 0-{MAX_CACHE_MIB}, got `{value}`"))
}

/// The NVMe controller's backing image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NvmeDisk {
    /// The shared zero image `target/nvme-test.img`, opened with `snapshot=on`: every boot sees a blank disk and
    /// writes nothing to it.
    #[default]
    Scratch,
    /// A private image of this process (`persistent_nvme_image(n)`), written for real: a reboot on it sees what the
    /// previous boot wrote (`e2e`'s restart check).
    Persistent(u32),
    /// `Persistent`, with the guest's flush commands not passed on to the host (`cache=unsafe`): QEMU's writes still
    /// reach the host's page cache before they complete, so only a host crash could lose them, never a QEMU kill;
    /// for checks that measure space rather than durability (`e2e`'s overwrite run), where a host fdatasync per
    /// group commit would dominate the run time.
    PersistentNoHostFlush(u32),
}

/// The network backend of the guest's virtio-net device (`--net`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Net {
    /// QEMU's user network (slirp): the guest is `GUEST_IP`, reached from the host through `hostfwd` ports.
    #[default]
    User,
    /// The host tap device `TAP_DEV` (made by `sudo scripts/tap-setup.sh`): the guest is `TAP_GUEST_IP`, the host
    /// `TAP_HOST_IP`, reached directly; the kernel gets its address through the fw_cfg file `NET_CONFIG_FW_CFG`. One
    /// VM at a time (`claim_tap`).
    Tap,
}

impl Net {
    /// `--net`'s value.
    pub fn parse(value: &str) -> std::result::Result<Net, String> {
        match value {
            "user" => Ok(Net::User),
            "tap" => Ok(Net::Tap),
            other => Err(format!("`--net` must be `user` or `tap`, got `{other}`")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Net::User => "user",
            Net::Tap => "tap",
        }
    }

    /// The guest's address on this network.
    pub fn guest_ip(self) -> &'static str {
        match self {
            Net::User => GUEST_IP,
            Net::Tap => TAP_GUEST_IP,
        }
    }
}

/// The host tap device of `--net tap` and the addresses on it (`scripts/tap-setup.sh`).
pub const TAP_DEV: &str = "sifr0";
pub const TAP_HOST_IP: &str = "10.0.3.1";
pub const TAP_GUEST_IP: &str = "10.0.3.2";
pub const TAP_PREFIX: u8 = 24;
/// fw_cfg file with the guest's IPv4 configuration (`kernel/src/net/config.rs`, `NET_CONFIG_FILE`): without it the
/// kernel uses slirp's addresses.
pub const NET_CONFIG_FW_CFG: &str = "opt/sifrdb/net";
/// What to do when the tap device is missing or wrong.
const TAP_HINT: &str = "create it with `sudo scripts/tap-setup.sh` (again after every host or WSL restart)";

/// The kernel's configuration on the tap device: `<guest>/<prefix> <host>`.
pub fn tap_net_config() -> String {
    format!("{TAP_GUEST_IP}/{TAP_PREFIX} {TAP_HOST_IP}")
}

/// The tap backend on `TAP_DEV` with one queue per vCPU (`queues=VM_SMP`, roadmap 4.3b): the guest drives one
/// virtio-net queue pair per core (`mq=on` on the device, `tap_device`), and the host's tun driver steers each flow to
/// the queue the guest last sent it on (automq). `vhost`: the in-kernel vhost-net data path, one vhost thread per
/// queue (needs `/dev/vhost-net` read-write; `vhost_usable`).
pub fn tap_netdev(vhost: bool) -> String {
    format!(
        "tap,id=n0,ifname={TAP_DEV},script=no,downscript=no,queues={VM_SMP},vhost={}",
        if vhost { "on" } else { "off" }
    )
}

/// The virtio-net device on the tap: modern only, multiqueue with `VM_SMP` pairs (QEMU then offers `MQ` with
/// `max_virtqueue_pairs` = the netdev's queues), and `2 · VM_SMP + 2` MSI-X vectors (one per queue, one for the control
/// queue, one for configuration changes: QEMU's sizing for `mq=on`; the guest polls and assigns none).
pub fn tap_device() -> String {
    format!("{},mq=on,vectors={}", user_device(false), 2 * VM_SMP + 2)
}

/// The virtio-net device on the user network: modern only; with `mq` multiqueue (one pair: `QemuOptions::user_mq`).
pub fn user_device(mq: bool) -> String {
    format!("virtio-net-pci,netdev=n0,disable-legacy=on{}", if mq { ",mq=on" } else { "" })
}

/// Whether this user can open `/dev/vhost-net` (group `kvm` on Debian/Ubuntu). Prints a note once when not.
pub fn vhost_usable() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        let usable = OpenOptions::new().read(true).write(true).open("/dev/vhost-net").is_ok();
        if !usable {
            eprintln!(
                "xtask: note: /dev/vhost-net is not usable by this user (add yourself to its group, e.g. `kvm`); the \
                 tap runs without vhost (slower: QEMU's own thread moves the packets)"
            );
        }
        usable
    })
}

/// What `claim_tap` reads about `TAP_DEV` (sysfs and `ip -d link`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapState {
    /// `/sys/class/net/<dev>/tun_flags`; `None` if the device is not a tun/tap device.
    pub tun_flags: Option<u32>,
    /// `/sys/class/net/<dev>/owner` (-1: none).
    pub owner: i64,
    /// `IFF_UP` in `/sys/class/net/<dev>/flags`.
    pub up: bool,
    /// Queues attached by some process, enabled and disabled (`numqueues` + `numdisabled`), if `ip` told.
    pub attached: Option<u32>,
}

/// Linux's `IFF_TAP` in `tun_flags`.
const IFF_TAP: u32 = 0x0002;

/// Why `TAP_DEV` in `state` (`None`: no such device) cannot be used by the user `uid`, if it cannot.
pub fn tap_problem(state: Option<TapState>, uid: u32) -> Option<String> {
    let Some(s) = state else { return Some(format!("there is no network device `{TAP_DEV}`: {TAP_HINT}")) };
    if s.tun_flags.is_none_or(|f| f & IFF_TAP == 0) {
        return Some(format!("`{TAP_DEV}` is not a tap device: delete it and {TAP_HINT}"));
    }
    if s.owner != i64::from(uid) {
        return Some(format!("tap `{TAP_DEV}` is owned by uid {}, not by you (uid {uid}): {TAP_HINT}", s.owner));
    }
    if !s.up {
        return Some(format!("tap `{TAP_DEV}` is down on the host (no {TAP_HOST_IP}): {TAP_HINT}"));
    }
    if let Some(n) = s.attached.filter(|&n| n > 0) {
        return Some(format!(
            "tap `{TAP_DEV}` is in use: another QEMU holds {n} of its queues (only one VM can use it at a time; see \
             `pgrep -a qemu-system`)"
        ));
    }
    None
}

/// `numqueues` + `numdisabled` from `ip -d link show <tap>` output, if both are there.
pub fn attached_queues(ip_output: &str) -> Option<u32> {
    let field = |name: &str| {
        let mut words = ip_output.split_whitespace();
        words.find(|w| *w == name)?;
        words.next()?.parse::<u32>().ok()
    };
    Some(field("numqueues")? + field("numdisabled")?)
}

/// A sysfs hex attribute (`0x1003\n`, as `flags` and `tun_flags` read).
fn sysfs_hex(text: &str) -> Option<u32> {
    u32::from_str_radix(text.trim().strip_prefix("0x")?, 16).ok()
}

fn tap_state() -> Option<TapState> {
    let dir = Path::new("/sys/class/net").join(TAP_DEV);
    let read = |name: &str| fs::read_to_string(dir.join(name)).ok();
    let flags = sysfs_hex(&read("flags")?)?;
    let attached = Command::new("ip")
        .args(["-d", "link", "show", TAP_DEV])
        .output()
        .ok()
        .and_then(|o| attached_queues(&String::from_utf8_lossy(&o.stdout)));
    Some(TapState {
        tun_flags: read("tun_flags").as_deref().and_then(sysfs_hex),
        owner: read("owner").and_then(|s| s.trim().parse().ok()).unwrap_or(-1),
        up: flags & 1 != 0,
        attached,
    })
}

/// The lock file of `TAP_DEV`: a fixed path (not `$TMPDIR`, which can differ between shells), shared by every
/// checkout and xtask process of this host.
const TAP_LOCK: &str = "/tmp/sifrdb-sifr0.lock";

/// Exclusive use of `TAP_DEV` for one VM: an advisory lock on `TAP_LOCK` (`lock_exclusive`; the kernel drops it when
/// the process ends, however it ends), taken after checking
/// that the device exists, is ours, is up and has no queue attached (by a QEMU that xtask did not start). Hold it
/// while the VM runs. A multi-queue tap would otherwise let a second QEMU attach queues of its own and take a share of
/// the first one's traffic.
pub struct TapLease {
    _lock: fs::File,
}

/// Takes the `TapLease`, or says clearly why the tap cannot be used.
pub fn claim_tap() -> Result<TapLease> {
    let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata("/proc/self").map_err(|e| format!("/proc/self: {e}"))?);
    let lock = lock_exclusive(Path::new(TAP_LOCK)).map_err(|e| match e {
        LockError::Busy => {
            format!(
                "tap `{TAP_DEV}` is in use by another xtask run (lock {TAP_LOCK}): only one VM can use it at a time"
            )
        }
        LockError::Io(e) => format!("locking {TAP_LOCK}: {e}"),
    })?;
    if let Some(problem) = tap_problem(tap_state(), uid) {
        return Err(problem.into());
    }
    Ok(TapLease { _lock: lock })
}

/// Why `lock_exclusive` failed.
#[derive(Debug)]
pub enum LockError {
    /// Another open file holds the lock.
    Busy,
    Io(std::io::Error),
}

/// `path` (created if missing, never truncated) with an exclusive advisory lock (`flock`), or `Busy` if another open
/// file holds it. The lock lasts as long as the returned file.
pub fn lock_exclusive(path: &Path) -> std::result::Result<fs::File, LockError> {
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(LockError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(LockError::Busy),
        Err(fs::TryLockError::Error(e)) => Err(LockError::Io(e)),
    }
}

/// A hint for QEMU output that says it could not open the tap device or set up vhost-net for it, if it does.
pub fn tap_failure_hint(output: &[u8]) -> Option<String> {
    if contains(output, b"vhost") {
        return Some(format!(
            "QEMU could not set up vhost-net for tap `{TAP_DEV}`: check that /dev/vhost-net exists (`modprobe \
             vhost_net`) and that you can open it read-write (its group, e.g. `kvm`)"
        ));
    }
    (contains(output, b"/dev/net/tun") || contains(output, format!("ifname={TAP_DEV}").as_bytes())).then(|| {
        format!(
            "QEMU could not attach tap `{TAP_DEV}`: another VM may hold it (only one at a time), or it was recreated \
             without multi_queue; {TAP_HINT}"
        )
    })
}

/// The guest's address on QEMU user networking and the port `hostfwd` forwards to (the kernel's echo server,
/// `kernel/src/net/echo.rs`).
pub const GUEST_IP: &str = "10.0.2.15";
pub const GUEST_ECHO_PORT: u16 = 7;
/// The guest's Redis server (`kernel/src/kv/server.rs`, `KV_PORT`).
pub const GUEST_REDIS_PORT: u16 = 6379;

/// Boots `image` with serial (and the QEMU monitor, multiplexed) on stdio. Success when the user quits (exit 0) or the
/// kernel reports success.
pub fn run(image: &Path, opts: QemuOptions) -> Result<ExitCode> {
    let mut vm = Vm::new(image, opts, None, None)?;
    if opts.net == Net::Tap {
        println!(
            "xtask: the guest is {TAP_GUEST_IP} on tap {TAP_DEV} (the host is {TAP_HOST_IP}); once it prints `echo: \
             listening`, try `redis-cli -h {TAP_GUEST_IP}` or `nc {TAP_GUEST_IP} {GUEST_ECHO_PORT}`"
        );
    }
    let status = if opts.net == Net::Tap {
        run_watching_firmware(&mut vm)?
    } else {
        vm.command.status().map_err(|e| format!("running qemu-system-x86_64: {e}"))?
    };
    Ok(match Outcome::from_status(status) {
        Outcome::Success | Outcome::NoReport(Some(0)) => ExitCode::SUCCESS,
        Outcome::Failed => {
            eprintln!("xtask: kernel reported failure");
            ExitCode::FAILURE
        }
        Outcome::NoReport(code) => {
            eprintln!("xtask: QEMU exited without reporting ({status})");
            ExitCode::from(code.and_then(|c| u8::try_from(c).ok()).filter(|&c| c != 0).unwrap_or(1))
        }
    })
}

/// `run` on the tap: the serial output is passed through, and a boot whose firmware stalls before it loads the boot
/// disk (`e2e::boot_tap`: seen on this host right after another VM used the tap) is stopped and booted again, up to
/// `e2e::TAP_BOOT_ATTEMPTS` times, keeping the tap lease.
fn run_watching_firmware(vm: &mut Vm) -> Result<ExitStatus> {
    use std::{
        io::Write,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    let marker = crate::e2e::FIRMWARE_MARKER.as_bytes();
    for attempt in 1..=crate::e2e::TAP_BOOT_ATTEMPTS {
        let mut child =
            vm.command.stdout(Stdio::piped()).spawn().map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
        let seen = Arc::new(AtomicBool::new(false));
        let pump = child.stdout.take().map(|mut out| {
            let seen = Arc::clone(&seen);
            thread::spawn(move || {
                let (mut buf, mut tail) = ([0u8; 4096], Vec::new());
                let mut stdout = std::io::stdout();
                while let Ok(n) = out.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let _ = stdout.write_all(&buf[..n]).and_then(|()| stdout.flush());
                    if !seen.load(Ordering::Relaxed) {
                        // The marker may straddle two reads: keep the last bytes of the previous one.
                        tail.extend_from_slice(&buf[..n]);
                        if contains(&tail, marker) {
                            seen.store(true, Ordering::Relaxed);
                        }
                        let keep = tail.len().saturating_sub(marker.len());
                        tail.drain(..keep);
                    }
                }
            })
        });
        let deadline = Instant::now() + crate::e2e::FIRMWARE_WAIT;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| format!("waiting for QEMU: {e}"))? {
                if let Some(p) = pump {
                    let _ = p.join();
                }
                return Ok(status);
            }
            if seen.load(Ordering::Relaxed) {
                let status = child.wait().map_err(|e| format!("waiting for QEMU: {e}"))?;
                if let Some(p) = pump {
                    let _ = p.join();
                }
                return Ok(status);
            }
            if Instant::now() >= deadline && attempt < crate::e2e::TAP_BOOT_ATTEMPTS {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        // Our own child only.
        let _ = child.kill();
        let _ = child.wait();
        if let Some(p) = pump {
            let _ = p.join();
        }
        eprintln!(
            "xtask: the firmware did not load the boot disk within {} s (attempt {attempt}); booting again",
            crate::e2e::FIRMWARE_WAIT.as_secs()
        );
        // Let the host finish tearing down the stopped VM's tap queues (as `e2e::boot_tap`).
        thread::sleep(Duration::from_secs(1));
    }
    unreachable!("the last attempt waits for QEMU to exit")
}

/// fw_cfg file that carries `qemu-test --filter` to the kernel (`kernel/src/testing.rs`, `TEST_FILTER_FILE`).
pub const TEST_FILTER_FW_CFG: &str = "opt/sifrdb/test-filter";

/// fw_cfg file that carries a lib run's shard (`<i>/<n>`) to the kernel (`TEST_SHARD_FILE`).
pub const TEST_SHARD_FW_CFG: &str = "opt/sifrdb/test-shard";

/// fw_cfg file passed to every test run, telling the kernel whether a filter was passed (`TEST_PROBE_FILE`).
pub const TEST_PROBE_FW_CFG: &str = "opt/sifrdb/test-probe";

/// The probe's contents; the comma checks QEMU's `,,` escaping end to end.
fn probe_value(filtered: bool) -> &'static str {
    if filtered { "sifrdb,probe;filter=1" } else { "sifrdb,probe;filter=0" }
}

/// A finished (or killed) headless test run and everything QEMU printed: the guest's serial output, then QEMU's own
/// stderr (warnings, errors).
pub struct TestOutput {
    pub run: TestRun,
    pub output: Vec<u8>,
}

/// Boots `image` headless with no stdin, killing QEMU if it runs longer than `timeout`. `filter`, if any, is passed to
/// the kernel's test runner through fw_cfg, and so are `files` (`(name, contents)`: what a test executable needs, e.g.
/// a broken net configuration, `qemu_test::extra_fw_cfg`). QEMU's stdout and stderr are captured (not printed), so
/// concurrent runs don't interleave their output.
pub fn run_test(
    image: &Path,
    opts: QemuOptions,
    filter: Option<&str>,
    files: &[(&str, String)],
    timeout: Duration,
) -> Result<TestOutput> {
    let mut vm = Vm::new(image, opts, Some(TestArgs { filter, files }), None)?;
    let mut child = vm
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
    // Drained by threads while QEMU runs, so a full pipe never blocks the guest's serial output. They end when QEMU
    // exits (or is killed) and the pipes close.
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let collect = |stdout: Option<thread::JoinHandle<Vec<u8>>>, stderr: Option<thread::JoinHandle<Vec<u8>>>| {
        let mut output = stdout.and_then(|h| h.join().ok()).unwrap_or_default();
        output.extend(stderr.and_then(|h| h.join().ok()).unwrap_or_default());
        output
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(TestOutput {
                    run: TestRun::Finished(Outcome::from_status(status)),
                    output: collect(stdout, stderr),
                });
            }
            Ok(None) => {}
            Err(e) => {
                // Don't leave an unsupervised QEMU behind.
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("waiting for QEMU: {e}").into());
            }
        }
        if Instant::now() >= deadline {
            // QEMU may exit on its own between `try_wait` and `kill`; then `kill` fails harmlessly.
            let _ = child.kill();
            child.wait().map_err(|e| format!("waiting for killed QEMU: {e}"))?;
            return Ok(TestOutput { run: TestRun::TimedOut, output: collect(stdout, stderr) });
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Reads `pipe` to its end on a new thread.
fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        // A read error ends the capture early; what was read so far is kept.
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// OVMF's code and variable-store templates, fetched once per xtask process: the first call downloads OVMF if it is not
/// cached (needs network). Concurrent runs wait for that one fetch instead of each unpacking into the same directory.
fn ovmf() -> Result<&'static (PathBuf, PathBuf)> {
    static OVMF: OnceLock<std::result::Result<(PathBuf, PathBuf), String>> = OnceLock::new();
    let fetched = OVMF.get_or_init(|| {
        let ovmf =
            Prebuilt::fetch(Source::LATEST, target_dir().join("ovmf")).map_err(|e| format!("fetching OVMF: {e}"))?;
        Ok((ovmf.get_file(Arch::X64, FileType::Code), ovmf.get_file(Arch::X64, FileType::Vars)))
    });
    fetched.as_ref().map_err(|e| e.clone().into())
}

/// Checks once per xtask process that this QEMU has user networking (`-netdev user`, built only with libslirp; some
/// distribution builds leave it out), so a missing backend is a clear error instead of a QEMU start-up failure.
fn user_networking() -> Result<()> {
    static CHECK: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    CHECK
        .get_or_init(|| {
            let out = Command::new("qemu-system-x86_64")
                .args(["-netdev", "help"])
                .output()
                .map_err(|e| format!("running qemu-system-x86_64 -netdev help: {e}"))?;
            if has_user_netdev(&String::from_utf8_lossy(&out.stdout)) {
                Ok(())
            } else {
                Err("qemu-system-x86_64 has no `-netdev user` backend (built without libslirp): install a QEMU with \
                     user networking (e.g. Debian/Ubuntu `qemu-system-x86`, which links libslirp)"
                    .to_owned())
            }
        })
        .clone()
        .map_err(Into::into)
}

/// Whether `qemu-system-x86_64 -netdev help` output lists the `user` backend (one backend name per line).
fn has_user_netdev(help: &str) -> bool {
    help.lines().any(|l| l.trim() == "user")
}

/// What a test run passes to the kernel through fw_cfg.
#[derive(Clone, Copy)]
struct TestArgs<'a> {
    filter: Option<&'a str>,
    /// Further fw_cfg files: `(name, contents)`.
    files: &'a [(&'a str, String)],
}

/// A QEMU command line plus this run's private OVMF variable store, deleted when the run is over (drop), and with
/// `Net::Tap` the tap device's lease (released with it).
struct Vm {
    command: Command,
    vars: PathBuf,
    _tap: Option<TapLease>,
}

impl Vm {
    /// `test`: a test run (gets the probe and, if any, the filter through fw_cfg); `None` for `run`. `lease`: the tap
    /// lease a caller already holds (`Net::Tap`; claimed here if `None`).
    fn new(image: &Path, opts: QemuOptions, test: Option<TestArgs>, lease: Option<TapLease>) -> Result<Vm> {
        let (code, vars_template) = ovmf()?;
        let tap = match opts.net {
            Net::User => {
                user_networking()?;
                None
            }
            Net::Tap => Some(match lease {
                Some(lease) => lease,
                None => claim_tap()?,
            }),
        };
        let vhost = opts.net == Net::Tap && vhost_usable();
        // OVMF writes to its variable store, so each run gets a fresh, writable copy of its own (see `vars_path`).
        remove_stale_vars(image);
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let vars = vars_path(image, process::id(), RUNS.fetch_add(1, Ordering::Relaxed));
        fs::copy(vars_template, &vars).map_err(|e| format!("copying OVMF vars to {}: {e}", vars.display()))?;
        // Owns `vars` from here on, so an early return below still deletes it.
        let mut vm = Vm { command: Command::new("qemu-system-x86_64"), vars, _tap: tap };

        let forced = env::var(ACCEL_ENV).ok();
        let accel = choose_accel(forced.as_deref(), kvm_available())?;
        if accel == Accel::Tcg && forced.is_none() {
            eprintln!("xtask: /dev/kvm is not usable, falling back to TCG (slow)");
        }
        let nvme = match opts.disk {
            NvmeDisk::Scratch => nvme_image()?,
            NvmeDisk::Persistent(n) | NvmeDisk::PersistentNoHostFlush(n) => {
                let path = persistent_nvme_image(n);
                if !fs::metadata(&path).is_ok_and(|m| m.is_file() && valid_image_size(m.len())) {
                    return Err(format!(
                        "the persistent NVMe image {} is missing (PersistentImage::create)",
                        path.display()
                    )
                    .into());
                }
                path
            }
        };
        vm.command.args(qemu_args(accel, opts, vhost, code, &vm.vars, image, &nvme));
        if let Some(test) = test {
            vm.command.args(fw_cfg_string_args(TEST_PROBE_FW_CFG, probe_value(test.filter.is_some())));
            if let Some(filter) = test.filter {
                vm.command.args(fw_cfg_string_args(TEST_FILTER_FW_CFG, filter));
            }
            for (name, value) in test.files {
                vm.command.args(fw_cfg_string_args(name, value));
            }
        }
        Ok(vm)
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.vars);
    }
}

/// Size of the NVMe disk (sparse: it takes no space until written, and with `snapshot=on` it never is): 256 MiB per
/// core, room for each core's write-ahead log until checkpoints exist (M7).
pub const NVME_IMAGE_SIZE: u64 = 1 << 30;

/// Whether a persistent image of `len` bytes can back the controller: whole MiB, at least `MIN_NVME_IMAGE_SIZE` (the
/// kernel splits it into a range per core and refuses ranges too small for its layout).
fn valid_image_size(len: u64) -> bool {
    len >= MIN_NVME_IMAGE_SIZE && len.is_multiple_of(1 << 20)
}

/// The smallest persistent image `PersistentImage::create_sized` makes: 36 MiB per core (a core's log must hold a
/// group-commit batch of the kernel's WAL, a quarter of the range).
pub const MIN_NVME_IMAGE_SIZE: u64 = (36 << 20) * VM_SMP as u64;

/// The path of this process's persistent NVMe image number `n` (`NvmeDisk::Persistent`).
pub fn persistent_nvme_image(n: u32) -> PathBuf {
    target_dir().join(format!("nvme-persist-{}-{n}.img", process::id()))
}

/// Creates this process's persistent NVMe image number `n` afresh: `size` sparse zeros (`valid_image_size`; an old
/// one is truncated). The caller removes it when done (`remove_persistent_nvme_image`); images of processes that died
/// before they could are swept first (`sweep_stale_persistent_images`).
fn create_persistent_nvme_image(n: u32, size: u64) -> Result<PathBuf> {
    if !valid_image_size(size) {
        return Err(format!("a persistent NVMe image of {size} bytes: whole MiB from {MIN_NVME_IMAGE_SIZE}").into());
    }
    sweep_stale_persistent_images(&target_dir());
    let path = persistent_nvme_image(n);
    fs::create_dir_all(target_dir())
        .and_then(|()| fs::File::create(&path))
        .and_then(|file| file.set_len(size))
        .map_err(|e| format!("creating the NVMe image {}: {e}", path.display()))?;
    Ok(path)
}

/// The pid in a persistent image's file name (`nvme-persist-<pid>-<n>.img`).
fn persistent_image_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("nvme-persist-")?.strip_suffix(".img")?;
    let (pid, n) = rest.split_once('-')?;
    n.parse::<u32>().ok()?;
    pid.parse().ok()
}

/// Deletes the persistent images in `dir` whose process is gone (a killed xtask leaves its 1 GiB images behind).
fn sweep_stale_persistent_images(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(pid) = persistent_image_pid(&name.to_string_lossy())
            && !Path::new(&format!("/proc/{pid}")).exists()
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Deletes this process's persistent NVMe image number `n` (if it is there).
pub fn remove_persistent_nvme_image(n: u32) {
    let _ = fs::remove_file(persistent_nvme_image(n));
}

/// A persistent NVMe image of this process under a number no other check of it uses (`e2e`'s restart check and crash
/// loop run at once), created blank and deleted on drop.
pub struct PersistentImage(u32);

impl PersistentImage {
    pub fn create() -> Result<PersistentImage> {
        PersistentImage::create_sized(NVME_IMAGE_SIZE)
    }

    /// An image of `size` bytes instead of `NVME_IMAGE_SIZE` (whole MiB, at least `MIN_NVME_IMAGE_SIZE`): smaller
    /// ranges per core, so a check fills a core's table area sooner (`e2e`'s overwrite run).
    pub fn create_sized(size: u64) -> Result<PersistentImage> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        create_persistent_nvme_image(n, size)?;
        Ok(PersistentImage(n))
    }

    /// The disk option that boots on this image.
    pub fn disk(&self) -> NvmeDisk {
        NvmeDisk::Persistent(self.0)
    }

    /// The image file (for a disk of another VM, e.g. `bench`'s Redis guest's data disk).
    pub fn path(&self) -> PathBuf {
        persistent_nvme_image(self.0)
    }

    /// The disk option that boots on this image without passing the guest's flushes on to the host
    /// (`NvmeDisk::PersistentNoHostFlush`).
    pub fn disk_without_host_flushes(&self) -> NvmeDisk {
        NvmeDisk::PersistentNoHostFlush(self.0)
    }
}

impl Drop for PersistentImage {
    fn drop(&mut self) {
        remove_persistent_nvme_image(self.0);
    }
}

/// The NVMe controller's backing image, `target/nvme-test.img`: `NVME_IMAGE_SIZE` of zeros, created on first use.
/// Concurrent runs stay safe: a missing or wrong-sized file is replaced by renaming a complete file of this process's
/// own over it (atomic; every candidate is identical zeros, and a QEMU that already opened the old file keeps it), and
/// QEMU opens it read-only (`snapshot=on`), so no run ever writes it.
fn nvme_image() -> Result<PathBuf> {
    let path = target_dir().join("nvme-test.img");
    if fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == NVME_IMAGE_SIZE) {
        return Ok(path);
    }
    static TEMPS: AtomicU32 = AtomicU32::new(0);
    let temp =
        target_dir().join(format!("nvme-test.img.tmp.{}-{}", process::id(), TEMPS.fetch_add(1, Ordering::Relaxed)));
    let made = fs::create_dir_all(target_dir())
        .and_then(|()| fs::File::create(&temp))
        .and_then(|file| file.set_len(NVME_IMAGE_SIZE))
        .and_then(|()| fs::rename(&temp, &path));
    if let Err(e) = made {
        let _ = fs::remove_file(&temp);
        return Err(format!("creating the NVMe test image {}: {e}", path.display()).into());
    }
    Ok(path)
}

/// Every VM's CPUs (`-smp`) and memory (`-m`), the shape benchmarks report.
pub const VM_SMP: u32 = 4;
pub const VM_MEM: &str = "4G";

/// The QEMU arguments shared by `run` and `qemu-test`; `vhost` only matters with `Net::Tap`.
fn qemu_args(
    accel: Accel,
    opts: QemuOptions,
    vhost: bool,
    ovmf_code: &Path,
    vars: &Path,
    image: &Path,
    nvme: &Path,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["-machine".to_owned(), "q35".to_owned()];
    args.extend(["-m".to_owned(), VM_MEM.to_owned(), "-smp".to_owned(), VM_SMP.to_string()]);
    args.extend(["-display", "none", "-no-reboot"].map(str::to_owned));
    // Serial and the QEMU monitor share stdio (Ctrl-A C switches, Ctrl-A X quits), as with `-nographic`, but with
    // `signal=on`: `-nographic` turns it off, so Ctrl-C went to the guest and could not stop QEMU.
    args.extend(
        ["-chardev", "stdio,id=con,mux=on,signal=on", "-serial", "chardev:con", "-mon", "chardev=con"]
            .map(str::to_owned),
    );
    args.extend(["-accel".to_owned(), accel.name().to_owned(), "-cpu".to_owned(), accel.cpu(opts)]);
    args.push("-drive".to_owned());
    args.push(format!("if=pflash,format=raw,readonly=on,file={}", ovmf_code.display()));
    args.push("-drive".to_owned());
    args.push(format!("if=pflash,format=raw,file={}", vars.display()));
    // `snapshot=on`: guest writes go to a temporary overlay and the image is only opened for reading, so concurrent
    // runs of the same image don't fight over QEMU's write lock (and a run can't modify the image).
    // `bootindex=0` on the boot disk (the image on q35's AHCI port 0): OVMF boots it first instead of trying the NVMe
    // controller (which is earlier in PCI order) and failing.
    args.push("-drive".to_owned());
    args.push(format!("if=none,id=boot0,format=raw,snapshot=on,file={}", image.display()));
    args.extend(["-device", "ide-hd,drive=boot0,bus=ide.0,bootindex=0"].map(str::to_owned));
    // Lets the kernel end the run with an exit code (see `Outcome`).
    args.extend(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"].map(str::to_owned));
    // The devices the database drives (ADR 0003): an NVMe controller on a small scratch disk (`snapshot=on`, as
    // above: writes go to a temporary overlay) behind a PCIe root port (so enumeration crosses a bridge: the NVMe
    // sits on bus 1), and a modern-only virtio-net device on QEMU user networking or the host tap device (whose
    // address the kernel reads from fw_cfg).
    // A persistent disk (`NvmeDisk::Persistent`) is written for real; it is private to its run.
    let snapshot = match opts.disk {
        NvmeDisk::Scratch => "snapshot=on,",
        NvmeDisk::Persistent(_) => "",
        NvmeDisk::PersistentNoHostFlush(_) => "cache=unsafe,",
    };
    args.push("-drive".to_owned());
    args.push(format!("if=none,id=nvm0,format=raw,{snapshot}file={}", nvme.display()));
    args.extend(
        [
            "-device",
            "pcie-root-port,id=rp0,bus=pcie.0,chassis=1,slot=1",
            "-device",
            "nvme,serial=sifr0,drive=nvm0,bus=rp0",
        ]
        .map(str::to_owned),
    );
    args.extend(fw_cfg_string_args(WAL_FW_CFG, opts.wal.name()));
    if let Some(mib) = opts.memtable {
        args.extend(fw_cfg_string_args(MEMTABLE_FW_CFG, &mib.to_string()));
    }
    if let Some(mib) = opts.cache {
        args.extend(fw_cfg_string_args(CACHE_FW_CFG, &mib.to_string()));
    }
    match opts.net {
        Net::User => {
            args.extend(["-netdev".to_owned(), netdev(opts.hostfwd, opts.redis_fwd)]);
            args.extend(["-device".to_owned(), user_device(opts.user_mq)]);
        }
        Net::Tap => {
            args.extend(["-netdev".to_owned(), tap_netdev(vhost)]);
            args.extend(fw_cfg_string_args(NET_CONFIG_FW_CFG, &tap_net_config()));
            args.extend(["-device".to_owned(), tap_device()]);
        }
    }
    args
}

/// The user-networking backend, with host-to-guest TCP forwards (bound to 127.0.0.1 only) to the echo server if
/// `hostfwd` is set and to the Redis server if `redis` is.
pub fn netdev(hostfwd: Option<u16>, redis: Option<u16>) -> String {
    let mut s = "user,id=n0".to_owned();
    if let Some(port) = hostfwd {
        s.push_str(&format!(",hostfwd=tcp:127.0.0.1:{port}-{GUEST_IP}:{GUEST_ECHO_PORT}"));
    }
    if let Some(port) = redis {
        s.push_str(&format!(",hostfwd=tcp:127.0.0.1:{port}-{GUEST_IP}:{GUEST_REDIS_PORT}"));
    }
    s
}

/// A QEMU that runs until it is killed (`e2e`'s server): headless, no stdin, its output collected as it comes.
/// Dropping it stops QEMU and waits for it; its OVMF variable store goes with the `Vm`. QEMU runs under coreutils
/// `timeout` (`bounded`), so it also ends if xtask dies without dropping it (SIGKILL): a busy-polling guest never
/// exits by itself. Ctrl-C reaches QEMU directly (`timeout --foreground` keeps it in the terminal's process group).
pub struct Service {
    child: process::Child,
    output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    readers: Vec<thread::JoinHandle<()>>,
    /// The SifrDB VM's OVMF variable store (deleted with it); `None` for another command (`spawn_command`).
    _vm: Option<Vm>,
}

/// Seconds `timeout` waits after its SIGTERM before it sends SIGKILL, and `Service::kill` after its own SIGTERM.
const KILL_AFTER: Duration = Duration::from_secs(5);

/// `command` under `timeout --foreground --kill-after=5 <lifetime>`: SIGTERM after `lifetime`, SIGKILL 5 s later.
/// `--foreground` keeps it in our process group (else `timeout` makes its own and Ctrl-C would not reach QEMU); a
/// SIGTERM sent to `timeout` is passed on to the command.
pub fn bounded(command: &Command, lifetime: Duration) -> Command {
    let mut bounded = Command::new("timeout");
    bounded
        .arg("--foreground")
        .arg(format!("--kill-after={}", KILL_AFTER.as_secs()))
        .arg(format!("{}s", lifetime.as_secs().max(1)))
        .arg(command.get_program())
        .args(command.get_args());
    bounded
}

/// Boots `image` as a [`Service`] that QEMU's `timeout` ends after `lifetime` at the latest.
pub fn spawn_service(image: &Path, opts: QemuOptions, lifetime: Duration) -> Result<Service> {
    spawn_service_leased(image, opts, lifetime, None)
}

/// `spawn_service` on the tap lease the caller holds (`Net::Tap`; claimed if `None`): the tap is never free between
/// the caller's claim and this VM (`Service::stop_keeping_tap` hands it back for the next boot).
pub fn spawn_service_leased(
    image: &Path,
    opts: QemuOptions,
    lifetime: Duration,
    lease: Option<TapLease>,
) -> Result<Service> {
    let vm = Vm::new(image, opts, None, lease)?;
    let command = bounded(&vm.command, lifetime);
    spawn(command, Some(vm))
}

/// Runs another QEMU `command` (e.g. `bench --redis-baseline`'s Linux guest) as a [`Service`], ended after `lifetime`
/// at the latest.
pub fn spawn_command(command: &Command, lifetime: Duration) -> Result<Service> {
    spawn(bounded(command, lifetime), None)
}

fn spawn(mut command: Command, vm: Option<Vm>) -> Result<Service> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
    let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    // Both pipes into one buffer, as they come (serial on stdout, QEMU's own errors on stderr).
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
    ];
    for mut pipe in pipes.into_iter().flatten() {
        let output = std::sync::Arc::clone(&output);
        readers.push(thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                output.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&buf[..n]);
            }
        }));
    }
    Ok(Service { child, output, readers, _vm: vm })
}

/// How waiting for a marker ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Wait {
    Found,
    /// QEMU exited first (with this status).
    Exited(Option<i32>),
    TimedOut,
}

impl Service {
    /// Everything QEMU printed so far.
    pub fn output(&self) -> Vec<u8> {
        self.output.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// QEMU's exit status if it has exited (`Some(None)`: killed by a signal or not waitable), else `None`.
    pub fn exited(&mut self) -> Option<Option<i32>> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.code()),
            Ok(None) => None,
            Err(_) => Some(None),
        }
    }

    /// Waits until the output contains `marker`, QEMU exits, or `timeout` passes.
    pub fn wait_for(&mut self, marker: &str, timeout: Duration) -> Wait {
        self.wait_for_from(0, marker, timeout)
    }

    /// `wait_for`, looking only at the output from byte `from` on (what came after an earlier `output()`).
    pub fn wait_for_from(&mut self, from: usize, marker: &str, timeout: Duration) -> Wait {
        self.wait_polling(from, marker, &[], timeout, Duration::from_millis(20)).0
    }

    /// `wait_for`, looking every millisecond instead of every 20 (`e2e_crash` kills a boot a few ms after a line).
    pub fn wait_for_closely(&mut self, marker: &str, timeout: Duration) -> Wait {
        self.wait_polling(0, marker, &[], timeout, Duration::from_millis(1)).0
    }

    /// `wait_for`, also noting when each line of `watch` first appeared (looked for every 5 ms; `None`: never).
    pub fn wait_watching(&mut self, marker: &str, watch: &[&str], timeout: Duration) -> (Wait, Vec<Option<Instant>>) {
        self.wait_polling(0, marker, watch, timeout, Duration::from_millis(5))
    }

    fn wait_polling(
        &mut self,
        from: usize,
        marker: &str,
        watch: &[&str],
        timeout: Duration,
        poll: Duration,
    ) -> (Wait, Vec<Option<Instant>>) {
        let deadline = Instant::now() + timeout;
        let mut seen = vec![None; watch.len()];
        loop {
            let output = self.output();
            let output = output.get(from..).unwrap_or_default();
            let now = Instant::now();
            for (line, at) in watch.iter().zip(&mut seen) {
                if at.is_none() && contains(output, line.as_bytes()) {
                    *at = Some(now);
                }
            }
            if contains(output, marker.as_bytes()) {
                return (Wait::Found, seen);
            }
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    // Let the readers take the last output (an error message) before the caller looks at it.
                    for reader in self.readers.drain(..) {
                        let _ = reader.join();
                    }
                    return (Wait::Exited(status.code()), seen);
                }
                Ok(None) => {}
                Err(_) => return (Wait::Exited(None), seen),
            }
            if now >= deadline {
                return (Wait::TimedOut, seen);
            }
            thread::sleep(poll);
        }
    }

    /// Kills QEMU and waits for it and its readers; returns everything it printed.
    pub fn stop(mut self) -> Vec<u8> {
        self.kill();
        self.output()
    }

    /// `stop`, keeping the VM's tap lease (if any) for the caller's next boot instead of releasing it.
    pub fn stop_keeping_tap(mut self) -> (Vec<u8>, Option<TapLease>) {
        self.kill();
        let lease = self._vm.as_mut().and_then(|vm| vm._tap.take());
        (self.output(), lease)
    }

    /// Kills QEMU itself with SIGKILL, as a crash would end it (no shutdown: the guest is cut off mid-run, and QEMU
    /// flushes nothing), waits for it, and returns everything it printed. QEMU is the only child of its `timeout`
    /// (`bounded`), which then exits.
    pub fn crash(mut self) -> Vec<u8> {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = Command::new("pkill")
                .args(["-KILL", "-P", &self.child.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + KILL_AFTER;
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
        self.kill();
        self.output()
    }

    fn kill(&mut self) {
        // SIGTERM first: `timeout` passes it on to QEMU (a SIGKILL would end `timeout` alone and orphan QEMU until its
        // lifetime ran out). The child is not reaped yet, so its pid cannot have been reused. If it is still there
        // after `KILL_AFTER`, SIGKILL. QEMU may have exited on its own; then both fail harmlessly.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let deadline = Instant::now() + KILL_AFTER;
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Whether `haystack` contains `needle`.
pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// `-fw_cfg name=<name>,string=<value>`: QEMU exposes `value` (no NUL added) as the fw_cfg file `name`. QEMU's option
/// parser splits on `,`, so a comma in the value is written `,,`.
pub fn fw_cfg_string_args(name: &str, value: &str) -> [String; 2] {
    ["-fw_cfg".to_owned(), format!("name={name},string={}", value.replace(',', ",,"))]
}

/// `<image>.vars.<pid>-<run>.fd`: per image, so images in the same directory don't share one, per xtask process and per
/// run within it, so concurrent runs of the same image (e.g. `ci`'s x2APIC and xAPIC runs, or two xtask processes)
/// don't either (QEMU write-locks it). Deleted after the run.
fn vars_path(image: &Path, pid: u32, run: u32) -> PathBuf {
    let mut name = OsString::from(image.as_os_str());
    name.push(format!(".vars.{pid}-{run}.fd"));
    PathBuf::from(name)
}

/// Deletes `<image>.vars.<pid>[-<run>].fd` files whose xtask process is gone. Ctrl-C reaches xtask as well as QEMU, so xtask
/// can die before `Vm`'s drop deletes its file.
fn remove_stale_vars(image: &Path) {
    let (Some(dir), Some(name)) = (image.parent(), image.file_name()) else { return };
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let file = entry.file_name();
        if stale_vars_pid(name, &file).is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The pid in `file` if it is `<image_name>.vars.<pid>-<run>.fd` (or the older `<image_name>.vars.<pid>.fd`).
fn stale_vars_pid(image_name: &std::ffi::OsStr, file: &std::ffi::OsStr) -> Option<u32> {
    let rest = file.to_str()?.strip_prefix(image_name.to_str()?)?.strip_prefix(".vars.")?.strip_suffix(".fd")?;
    match rest.split_once('-') {
        Some((pid, run)) => run.parse::<u32>().ok().and(pid.parse().ok()),
        None => rest.parse().ok(),
    }
}

/// Environment variable that forces the accelerator: `kvm` or `tcg` (e.g. to check the kernel's TCG fallbacks on a
/// machine with KVM). Unset or empty: KVM when `/dev/kvm` is usable, else TCG.
pub const ACCEL_ENV: &str = "SIFRDB_ACCEL";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accel {
    Kvm,
    Tcg,
}

impl Accel {
    fn name(self) -> &'static str {
        match self {
            Accel::Kvm => "kvm",
            Accel::Tcg => "tcg",
        }
    }

    fn cpu(self, opts: QemuOptions) -> String {
        let base = match self {
            // `+invtsc` exposes the invariant-TSC bit (CPUID 0x80000007 EDX[8]); it blocks live migration, which we
            // don't use. With it, QEMU also fills the hypervisor timing leaf 0x40000010 (TSC and LAPIC kHz).
            Accel::Kvm => "host,+invtsc",
            // TCG can't provide invtsc (QEMU warns and drops it), so it is not requested.
            Accel::Tcg => "max",
        };
        if opts.no_x2apic { format!("{base},-x2apic") } else { base.to_owned() }
    }
}

/// The accelerator and `-cpu` value a VM booted now with `opts` gets (`kvm`/`tcg`, e.g. `host,+invtsc`), for reports.
pub fn accel_and_cpu(opts: QemuOptions) -> Result<(&'static str, String)> {
    let accel = choose_accel(env::var(ACCEL_ENV).ok().as_deref(), kvm_available())?;
    Ok((accel.name(), accel.cpu(opts)))
}

fn choose_accel(forced: Option<&str>, kvm_available: bool) -> Result<Accel> {
    match forced.map(str::trim) {
        None | Some("") => Ok(if kvm_available { Accel::Kvm } else { Accel::Tcg }),
        Some("tcg") => Ok(Accel::Tcg),
        Some("kvm") if kvm_available => Ok(Accel::Kvm),
        Some("kvm") => Err(format!("{ACCEL_ENV}=kvm but /dev/kvm is not usable").into()),
        Some(other) => Err(format!("{ACCEL_ENV} must be `kvm` or `tcg`, got `{other}`").into()),
    }
}

fn kvm_available() -> bool {
    OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    /// A wait status for a normal exit with `code` (the code sits in bits 8..16).
    fn exited(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn decodes_isa_debug_exit_codes() {
        assert_eq!(Outcome::from_status(exited(33)), Outcome::Success);
        assert_eq!(Outcome::from_status(exited(35)), Outcome::Failed);
    }

    #[test]
    fn other_exits_are_unreported() {
        assert_eq!(Outcome::from_status(exited(0)), Outcome::NoReport(Some(0)));
        assert_eq!(Outcome::from_status(exited(1)), Outcome::NoReport(Some(1)));
        // Killed by SIGKILL: no exit code.
        assert_eq!(Outcome::from_status(ExitStatus::from_raw(9)), Outcome::NoReport(None));
    }

    #[test]
    fn accel_defaults_to_kvm_when_available() {
        assert_eq!(choose_accel(None, true).unwrap(), Accel::Kvm);
        assert_eq!(choose_accel(Some(""), true).unwrap(), Accel::Kvm);
        assert_eq!(choose_accel(None, false).unwrap(), Accel::Tcg);
    }

    #[test]
    fn accel_can_be_forced() {
        assert_eq!(choose_accel(Some("tcg"), true).unwrap(), Accel::Tcg);
        assert_eq!(choose_accel(Some("kvm"), true).unwrap(), Accel::Kvm);
        assert!(choose_accel(Some("kvm"), false).unwrap_err().to_string().contains("not usable"));
        assert!(choose_accel(Some("hvf"), true).unwrap_err().to_string().contains("must be `kvm` or `tcg`"));
    }

    #[test]
    fn kvm_requests_invariant_tsc() {
        let x2apic = QemuOptions::default();
        assert_eq!(Accel::Kvm.cpu(x2apic), "host,+invtsc");
        assert_eq!(Accel::Tcg.cpu(x2apic), "max");
    }

    #[test]
    fn no_x2apic_hides_it_from_the_guest() {
        let opts = QemuOptions { no_x2apic: true, ..QemuOptions::default() };
        assert_eq!(Accel::Kvm.cpu(opts), "host,+invtsc,-x2apic");
        assert_eq!(Accel::Tcg.cpu(opts), "max,-x2apic");
    }

    #[test]
    fn command_line() {
        let args = qemu_args(
            Accel::Kvm,
            QemuOptions {
                no_x2apic: true,
                hostfwd: None,
                redis_fwd: None,
                net: Net::User,
                user_mq: false,
                wal: Wal::On,
                memtable: None,
                cache: None,
                disk: NvmeDisk::Scratch,
            },
            false,
            Path::new("/o/code.fd"),
            Path::new("/t/k.img.vars.7.fd"),
            Path::new("/t/k.img"),
            Path::new("/t/nvme-test.img"),
        );
        assert_eq!(
            args.join(" "),
            "-machine q35 -m 4G -smp 4 -display none -no-reboot -chardev stdio,id=con,mux=on,signal=on \
             -serial chardev:con -mon chardev=con -accel kvm -cpu host,+invtsc,-x2apic \
             -drive if=pflash,format=raw,readonly=on,file=/o/code.fd \
             -drive if=pflash,format=raw,file=/t/k.img.vars.7.fd \
             -drive if=none,id=boot0,format=raw,snapshot=on,file=/t/k.img \
             -device ide-hd,drive=boot0,bus=ide.0,bootindex=0 -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
             -drive if=none,id=nvm0,format=raw,snapshot=on,file=/t/nvme-test.img \
             -device pcie-root-port,id=rp0,bus=pcie.0,chassis=1,slot=1 -device nvme,serial=sifr0,drive=nvm0,bus=rp0 \
             -fw_cfg name=opt/sifrdb/wal,string=on \
             -netdev user,id=n0 -device virtio-net-pci,netdev=n0,disable-legacy=on"
        );
        let default = qemu_args(
            Accel::Tcg,
            QemuOptions::default(),
            false,
            Path::new("c"),
            Path::new("v"),
            Path::new("i"),
            Path::new("n"),
        );
        assert!(default.join(" ").contains("-accel tcg -cpu max -drive"));
    }

    #[test]
    fn hostfwd_forwards_a_loopback_port_to_the_echo_port() {
        assert_eq!(netdev(None, None), "user,id=n0");
        assert_eq!(netdev(Some(40123), None), "user,id=n0,hostfwd=tcp:127.0.0.1:40123-10.0.2.15:7");
        assert_eq!(netdev(None, Some(40124)), "user,id=n0,hostfwd=tcp:127.0.0.1:40124-10.0.2.15:6379");
        assert_eq!(
            netdev(Some(1), Some(2)),
            "user,id=n0,hostfwd=tcp:127.0.0.1:1-10.0.2.15:7,hostfwd=tcp:127.0.0.1:2-10.0.2.15:6379"
        );
        let opts = QemuOptions { hostfwd: Some(5555), ..QemuOptions::default() };
        let args = qemu_args(Accel::Tcg, opts, false, Path::new("c"), Path::new("v"), Path::new("i"), Path::new("n"));
        assert!(args.join(" ").ends_with(concat!(
            "-netdev user,id=n0,hostfwd=tcp:127.0.0.1:5555-10.0.2.15:7 ",
            "-device virtio-net-pci,netdev=n0,disable-legacy=on"
        )));
    }

    #[test]
    fn tap_networking_uses_sifr0_and_passes_the_address_through_fw_cfg() {
        let opts = QemuOptions { net: Net::Tap, ..QemuOptions::default() };
        let line = |vhost| {
            qemu_args(Accel::Kvm, opts, vhost, Path::new("c"), Path::new("v"), Path::new("i"), Path::new("n")).join(" ")
        };
        let mq = QemuOptions { user_mq: true, ..QemuOptions::default() };
        let user = qemu_args(Accel::Kvm, mq, false, Path::new("c"), Path::new("v"), Path::new("i"), Path::new("n"));
        assert!(
            user.join(" ").ends_with("-netdev user,id=n0 -device virtio-net-pci,netdev=n0,disable-legacy=on,mq=on")
        );
        assert!(line(true).ends_with(concat!(
            "-netdev tap,id=n0,ifname=sifr0,script=no,downscript=no,queues=4,vhost=on ",
            "-fw_cfg name=opt/sifrdb/net,string=10.0.3.2/24 10.0.3.1 ",
            "-device virtio-net-pci,netdev=n0,disable-legacy=on,mq=on,vectors=10"
        )));
        assert_eq!(VM_SMP, 4, "the expected line above has 4 queues");
        assert!(line(false).contains(",queues=4,vhost=off "));
        assert!(!line(true).contains("-netdev user"));
        // The user network passes no net file (the kernel then uses slirp's addresses).
        let user = qemu_args(
            Accel::Kvm,
            QemuOptions::default(),
            true,
            Path::new("c"),
            Path::new("v"),
            Path::new("i"),
            Path::new("n"),
        );
        assert!(!user.join(" ").contains(NET_CONFIG_FW_CFG) && !user.join(" ").contains("tap"));
        assert_eq!((Net::User.guest_ip(), Net::Tap.guest_ip()), (GUEST_IP, "10.0.3.2"));
        assert_eq!(Net::default(), Net::User);
        for net in [Net::User, Net::Tap] {
            assert_eq!(Net::parse(net.name()), Ok(net));
        }
        assert!(Net::parse("bridge").unwrap_err().contains("`user` or `tap`"));
    }

    /// `--wal` reaches the kernel through fw_cfg (on by default); a persistent disk is opened for writing, the scratch
    /// one with `snapshot=on`.
    #[test]
    fn the_wal_switch_and_the_persistent_disk() {
        let line = |opts| {
            qemu_args(Accel::Kvm, opts, false, Path::new("c"), Path::new("v"), Path::new("i"), Path::new("/t/n.img"))
                .join(" ")
        };
        assert_eq!(QemuOptions::default().wal, Wal::On);
        assert!(line(QemuOptions::default()).contains(" -fw_cfg name=opt/sifrdb/wal,string=on "));
        let off = QemuOptions { wal: Wal::Off, ..QemuOptions::default() };
        assert!(line(off).contains(" -fw_cfg name=opt/sifrdb/wal,string=off "));
        assert!(line(QemuOptions::default()).contains("-drive if=none,id=nvm0,format=raw,snapshot=on,file=/t/n.img "));
        let persistent = QemuOptions { disk: NvmeDisk::Persistent(3), ..QemuOptions::default() };
        assert!(line(persistent).contains("-drive if=none,id=nvm0,format=raw,file=/t/n.img "));
        let no_flush = QemuOptions { disk: NvmeDisk::PersistentNoHostFlush(3), ..QemuOptions::default() };
        assert!(line(no_flush).contains("-drive if=none,id=nvm0,format=raw,cache=unsafe,file=/t/n.img "));
        for wal in [Wal::On, Wal::Off] {
            assert_eq!(Wal::parse(wal.name()), Ok(wal));
        }
        assert!(Wal::parse("yes").unwrap_err().contains("`on` or `off`"));
        // The kernel's copy of the name, and the words it accepts.
        let kernel = fs::read_to_string(crate::workspace_root().join("kernel/src/kv/wal.rs")).unwrap();
        assert!(kernel.contains(&format!("pub const WAL_FILE: &str = \"{WAL_FW_CFG}\";")));
        assert!(kernel.contains("None | Some(\"on\") => true,") && kernel.contains("Some(\"off\") => false,"));
    }

    /// `--memtable` reaches the kernel through fw_cfg only when given; the kernel reads the same file and range.
    #[test]
    fn the_memtable_size() {
        let line = |opts| {
            qemu_args(Accel::Kvm, opts, false, Path::new("c"), Path::new("v"), Path::new("i"), Path::new("/t/n.img"))
                .join(" ")
        };
        assert!(!line(QemuOptions::default()).contains(MEMTABLE_FW_CFG));
        let small = QemuOptions { memtable: Some(2), ..QemuOptions::default() };
        assert!(line(small).contains(" -fw_cfg name=opt/sifrdb/memtable,string=2 "));
        assert_eq!(parse_memtable("1"), Ok(1));
        assert_eq!(parse_memtable("1024"), Ok(1024));
        for bad in ["0", "1025", "-1", "x", ""] {
            assert!(parse_memtable(bad).unwrap_err().contains("1-1024"), "{bad}");
        }
        let kernel = fs::read_to_string(crate::workspace_root().join("kernel/src/kv/lsm.rs")).unwrap();
        assert!(kernel.contains(&format!("pub const MEMTABLE_FILE: &str = \"{MEMTABLE_FW_CFG}\";")));
        assert!(kernel.contains(&format!("Ok(mib @ 1..={MAX_MEMTABLE_MIB})")));
    }

    /// `--cache` reaches the kernel through fw_cfg only when given (0 included); the kernel reads the same file and
    /// range.
    #[test]
    fn the_cache_budget() {
        let line = |opts| {
            qemu_args(Accel::Kvm, opts, false, Path::new("c"), Path::new("v"), Path::new("i"), Path::new("/t/n.img"))
                .join(" ")
        };
        assert!(!line(QemuOptions::default()).contains(CACHE_FW_CFG));
        let off = QemuOptions { cache: Some(0), ..QemuOptions::default() };
        assert!(line(off).contains(" -fw_cfg name=opt/sifrdb/cache,string=0 "));
        let big = QemuOptions { cache: Some(128), ..QemuOptions::default() };
        assert!(line(big).contains(" -fw_cfg name=opt/sifrdb/cache,string=128 "));
        assert_eq!(parse_cache("0"), Ok(0));
        assert_eq!(parse_cache("1024"), Ok(1024));
        for bad in ["1025", "-1", "x", ""] {
            assert!(parse_cache(bad).unwrap_err().contains("0-1024"), "{bad}");
        }
        let kernel = fs::read_to_string(crate::workspace_root().join("kernel/src/kv/lsm.rs")).unwrap();
        assert!(kernel.contains(&format!("pub const CACHE_FILE: &str = \"{CACHE_FW_CFG}\";")));
        assert!(kernel.contains(&format!("pub const CACHE_MAX_MIB: usize = {MAX_CACHE_MIB};")));
    }

    /// A persistent image is created blank at the full size, private to this process and number, and removed.
    #[test]
    fn persistent_nvme_images_are_fresh_and_private() {
        let n = 900_000 + process::id() % 1000;
        let path = create_persistent_nvme_image(n, NVME_IMAGE_SIZE).unwrap();
        assert_eq!(path, persistent_nvme_image(n));
        assert!(path.file_name().unwrap().to_string_lossy().contains(&process::id().to_string()));
        assert_ne!(persistent_nvme_image(n), persistent_nvme_image(n + 1));
        fs::write(&path, b"old").unwrap();
        let path = create_persistent_nvme_image(n, NVME_IMAGE_SIZE).unwrap();
        let mut head = [0xffu8; 3];
        fs::File::open(&path).unwrap().read_exact(&mut head).unwrap();
        assert_eq!((fs::metadata(&path).unwrap().len(), head), (NVME_IMAGE_SIZE, [0; 3]), "not fresh");
        remove_persistent_nvme_image(n);
        assert!(!path.exists());
        // 256 MiB per core: room for each core's log.
        assert_eq!(NVME_IMAGE_SIZE / u64::from(VM_SMP), 256 << 20);
        // A smaller image, whole MiB from the minimum; other sizes are refused.
        let small = PersistentImage::create_sized(MIN_NVME_IMAGE_SIZE).unwrap();
        let NvmeDisk::Persistent(m) = small.disk() else { panic!("not persistent") };
        assert_eq!(fs::metadata(persistent_nvme_image(m)).unwrap().len(), MIN_NVME_IMAGE_SIZE);
        drop(small);
        assert!(!persistent_nvme_image(m).exists());
        for bad in [MIN_NVME_IMAGE_SIZE - (1 << 20), MIN_NVME_IMAGE_SIZE + 512, 0] {
            assert!(PersistentImage::create_sized(bad).is_err(), "{bad}");
        }
        assert!(valid_image_size(NVME_IMAGE_SIZE) && valid_image_size(MIN_NVME_IMAGE_SIZE));
        assert_eq!(MIN_NVME_IMAGE_SIZE / u64::from(VM_SMP), 36 << 20);
    }

    /// Images of dead processes are swept; this process's, other live ones' and other files are kept.
    #[test]
    fn stale_persistent_images_are_swept() {
        let dir = target_dir().join(format!("sweep-test-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        // pid 0x7fff_fff0 is above Linux's pid_max (4194304 at most).
        let dead = format!("nvme-persist-{}-0.img", 0x7fff_fff0u32);
        let mine = format!("nvme-persist-{}-3.img", process::id());
        for name in [dead.as_str(), mine.as_str(), "nvme-persist-x-1.img", "nvme-test.img"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        sweep_stale_persistent_images(&dir);
        assert!(!dir.join(&dead).exists());
        for kept in [mine.as_str(), "nvme-persist-x-1.img", "nvme-test.img"] {
            assert!(dir.join(kept).exists(), "{kept}");
        }
        assert_eq!(persistent_image_pid(&mine), Some(process::id()));
        assert_eq!(persistent_image_pid("nvme-persist-12-x.img"), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The kernel's copy of the fw_cfg name, and the kernel's parser's format (`<ip>/<prefix> <gateway>`).
    #[test]
    fn tap_config_matches_the_kernel() {
        let config = fs::read_to_string(crate::workspace_root().join("kernel/src/net/config.rs")).unwrap();
        assert!(config.contains(&format!("pub const NET_CONFIG_FILE: &str = \"{NET_CONFIG_FW_CFG}\";")));
        assert!(config.contains(&format!("parse(\"{}\")", tap_net_config())), "a kernel test parses our text");
        let max: usize = config
            .lines()
            .find_map(|l| l.strip_prefix("pub const MAX_NET_CONFIG_LEN: usize = ")?.strip_suffix(';')?.parse().ok())
            .expect("MAX_NET_CONFIG_LEN");
        assert!(tap_net_config().len() <= max);
        let setup = fs::read_to_string(crate::workspace_root().join("scripts/tap-setup.sh")).unwrap();
        assert!(setup.contains(&format!("DEV={TAP_DEV}\n")), "scripts/tap-setup.sh: DEV");
        assert!(setup.contains(&format!("HOST_ADDR={TAP_HOST_IP}/{TAP_PREFIX}\n")), "scripts/tap-setup.sh: HOST_ADDR");
        assert!(setup.contains(TAP_GUEST_IP) && setup.contains("multi_queue"));
    }

    fn tap(owner: i64) -> TapState {
        TapState { tun_flags: Some(0x1902), owner, up: true, attached: Some(0) }
    }

    #[test]
    fn a_missing_foreign_down_or_busy_tap_is_explained() {
        assert_eq!(tap_problem(Some(tap(1000)), 1000), None);
        assert_eq!(tap_problem(Some(TapState { attached: None, ..tap(1000) }), 1000), None, "no `ip`: not checked");
        let problem = |state, uid| tap_problem(state, uid).unwrap();
        let missing = problem(None, 1000);
        assert!(missing.contains("no network device `sifr0`") && missing.contains("sudo scripts/tap-setup.sh"));
        assert!(problem(Some(tap(0)), 1000).contains("owned by uid 0, not by you (uid 1000)"));
        assert!(problem(Some(tap(-1)), 1000).contains("sudo scripts/tap-setup.sh"));
        assert!(problem(Some(TapState { tun_flags: None, ..tap(1000) }), 1000).contains("not a tap device"));
        // A tun device (IFF_TUN = 1) is not a tap.
        assert!(problem(Some(TapState { tun_flags: Some(0x1001), ..tap(1000) }), 1000).contains("not a tap device"));
        assert!(problem(Some(TapState { up: false, ..tap(1000) }), 1000).contains("is down"));
        let busy = problem(Some(TapState { attached: Some(2), ..tap(1000) }), 1000);
        assert!(busy.contains("in use") && busy.contains("2 of its queues"), "{busy}");
    }

    #[test]
    fn attached_queues_come_from_ip_link() {
        // `ip -d link show sifr0` (iproute2 6.x), idle and with one VM attached (one queue enabled, one disabled).
        let idle = "3: sifr0: <NO-CARRIER,BROADCAST,MULTICAST,UP> mtu 1500 qdisc mq state DOWN\n    link/ether \
                    76:f0:46:14:10:bf brd ff:ff:ff:ff:ff:ff promiscuity 0\n    tun type tap pi off vnet_hdr off \
                    multi_queue numqueues 0 numdisabled 0 persist on user firas";
        assert_eq!(attached_queues(idle), Some(0));
        assert_eq!(attached_queues(&idle.replace("numqueues 0 numdisabled 0", "numqueues 1 numdisabled 1")), Some(2));
        assert_eq!(attached_queues("3: sifr0: <UP> mtu 1500"), None);
        assert_eq!(attached_queues("numqueues x numdisabled 0"), None);
    }

    #[test]
    fn qemu_tap_errors_get_a_hint() {
        let einval = b"qemu-system-x86_64: -netdev tap,id=n0,ifname=sifr0,script=no: could not configure \
                       /dev/net/tun (sifr0): Invalid argument\n";
        let hint = tap_failure_hint(einval).unwrap();
        assert!(hint.contains("another VM") && hint.contains("sudo scripts/tap-setup.sh"), "{hint}");
        assert_eq!(tap_failure_hint(b"qemu-system-x86_64: terminating on signal 15"), None);
        let vhost = tap_failure_hint(
            b"qemu-system-x86_64: -netdev tap,vhost=on: vhost-net requested but could not \
                                       be initialized\n",
        )
        .unwrap();
        assert!(vhost.contains("/dev/vhost-net") && vhost.contains("modprobe vhost_net"), "{vhost}");
    }

    /// The tap's lock: a second lock of the same file is refused while the first is held (the lock is per open
    /// file, so this works within one process), and works again once it is dropped. On a scratch file, never the
    /// real `TAP_LOCK`.
    #[test]
    fn a_locked_file_is_refused_until_its_holder_drops_it() {
        let dir = target_dir().join(format!("lock-test-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tap.lock");
        // Another test's `Command` forks this process: between its fork and exec the child holds a copy of every open
        // file (close-on-exec acts only at the exec), so a lock just dropped here may read `Busy` for a moment.
        let relock = |path: &Path| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match lock_exclusive(path) {
                    Err(LockError::Busy) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                    other => break other,
                }
            }
        };
        let first = relock(&path).expect("first lock");
        assert!(matches!(lock_exclusive(&path), Err(LockError::Busy)));
        drop(first);
        let again = relock(&path).expect("lock after the holder dropped it");
        // Never truncated: what a holder wrote stays.
        std::io::Write::write_all(&mut &again, b"x").unwrap();
        drop(again);
        drop(relock(&path).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"x");
        assert!(matches!(lock_exclusive(&dir.join("missing/tap.lock")), Err(LockError::Io(_))));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(TAP_LOCK, "/tmp/sifrdb-sifr0.lock");
    }

    #[test]
    fn sysfs_hex_attributes_parse() {
        assert_eq!(sysfs_hex("0x1003\n"), Some(0x1003));
        assert_eq!(sysfs_hex("0x1902"), Some(0x1902));
        assert_eq!(sysfs_hex(" 0x0\n"), Some(0));
        // Without the `0x` sysfs always writes, or not hex: not taken.
        assert_eq!(sysfs_hex("1003"), None);
        assert_eq!(sysfs_hex("0xzz"), None);
        assert_eq!(sysfs_hex(""), None);
        assert_eq!(sysfs_hex("0x1ffffffff"), None);
    }

    #[test]
    fn marker_search() {
        assert!(contains(b"abc echo: listening\n", b"echo: listening"));
        assert!(!contains(b"echo: listen", b"echo: listening"));
        assert!(contains(b"", b""));
        assert!(!contains(b"", b"x"));
    }

    /// The guest address and port `hostfwd` targets are the kernel's.
    #[test]
    fn kernel_echo_constants_match() {
        let echo = fs::read_to_string(crate::workspace_root().join("kernel/src/net/echo.rs")).unwrap();
        assert!(echo.contains(&format!("pub const ECHO_PORT: u16 = {GUEST_ECHO_PORT};")));
        let kv = fs::read_to_string(crate::workspace_root().join("kernel/src/kv/server.rs")).unwrap();
        assert!(kv.contains(&format!("pub const KV_PORT: u16 = {GUEST_REDIS_PORT};")));
        let net = fs::read_to_string(crate::workspace_root().join("kernel/src/net/mod.rs")).unwrap();
        let ip = GUEST_IP.replace('.', ", ");
        assert!(net.contains(&format!("pub const OUR_IP: [u8; 4] = [{ip}];")), "kernel/src/net/mod.rs: OUR_IP");
    }

    #[test]
    fn nvme_image_is_zeros_of_the_right_size_and_reused() {
        use std::io::{Seek, SeekFrom};
        let path = nvme_image().unwrap();
        assert_eq!(path, target_dir().join("nvme-test.img"));
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.len(), NVME_IMAGE_SIZE);
        // Its first and last 4 KiB read as zeros (QEMU only opens it read-only, so nothing writes it).
        let mut file = fs::File::open(&path).unwrap();
        for at in [0, NVME_IMAGE_SIZE - 4096] {
            let mut buf = [0xAAu8; 4096];
            file.seek(SeekFrom::Start(at)).unwrap();
            file.read_exact(&mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0), "nonzero bytes at {at:#x}");
        }
        // Concurrent callers all end with the same complete file.
        let paths: Vec<PathBuf> = (0..4)
            .map(|_| thread::spawn(|| nvme_image().map_err(|e| e.to_string())))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect();
        assert!(paths.iter().all(|p| *p == path));
        assert_eq!(fs::metadata(&path).unwrap().len(), NVME_IMAGE_SIZE);
        // No temporary file left behind by this process.
        let prefix = format!("nvme-test.img.tmp.{}-", process::id());
        let leftovers = fs::read_dir(target_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn user_netdev_is_detected_from_the_help_list() {
        assert!(has_user_netdev("Available netdev backend types:\nsocket\nstream\nuser\nl2tpv3\n"));
        assert!(!has_user_netdev("Available netdev backend types:\nsocket\ntap\nvhost-user\n"));
        assert!(!has_user_netdev(""));
    }

    #[test]
    fn stale_vars_names() {
        use std::ffi::OsStr;
        let img = OsStr::new("k-abc.img");
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img.vars.42.fd")), Some(42));
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img.vars.42-3.fd")), Some(42));
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img.vars.42-.fd")), None);
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img.vars.-3.fd")), None);
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img")), None);
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img.vars.fd")), None);
        assert_eq!(stale_vars_pid(img, OsStr::new("k-abc.img.vars.x.fd")), None);
        assert_eq!(stale_vars_pid(img, OsStr::new("other.img.vars.42.fd")), None);
    }

    #[test]
    fn vars_file_is_per_image_process_and_run() {
        assert_eq!(vars_path(Path::new("/t/deps/k-abc.img"), 42, 7), Path::new("/t/deps/k-abc.img.vars.42-7.fd"));
        assert_ne!(vars_path(Path::new("/i"), 1, 0), vars_path(Path::new("/i"), 1, 1));
    }

    #[test]
    fn fw_cfg_filter_is_a_string_file_with_commas_escaped() {
        assert_eq!(
            fw_cfg_string_args(TEST_FILTER_FW_CFG, "time::tests"),
            ["-fw_cfg", "name=opt/sifrdb/test-filter,string=time::tests"]
        );
        assert_eq!(fw_cfg_string_args("opt/x", "a,b,,c")[1], "name=opt/x,string=a,,b,,,,c");
        // QEMU warns about fw_cfg names outside `opt/`, and limits them to 55 bytes plus a NUL.
        for name in [TEST_FILTER_FW_CFG, TEST_PROBE_FW_CFG, TEST_SHARD_FW_CFG] {
            assert!(name.starts_with("opt/") && name.len() <= 55, "{name}");
        }
        assert_eq!(
            fw_cfg_string_args(TEST_PROBE_FW_CFG, probe_value(true))[1],
            "name=opt/sifrdb/test-probe,string=sifrdb,,probe;filter=1"
        );
        assert_eq!(probe_value(false), "sifrdb,probe;filter=0");
    }

    /// The kernel side (`kernel/src/testing.rs`) has its own copies of the fw_cfg names, the probe values and the
    /// filter length limit; they must agree with xtask's.
    #[test]
    fn kernel_constants_match() {
        let testing = fs::read_to_string(crate::workspace_root().join("kernel/src/testing.rs")).unwrap();
        for line in [
            format!("pub const TEST_FILTER_FILE: &str = \"{TEST_FILTER_FW_CFG}\";"),
            format!("pub const TEST_PROBE_FILE: &str = \"{TEST_PROBE_FW_CFG}\";"),
            format!("pub const TEST_SHARD_FILE: &str = \"{TEST_SHARD_FW_CFG}\";"),
            format!("pub const MAX_SHARDS: u32 = {};", crate::qemu_test::MAX_SHARDS),
            format!("pub const MAX_FILTER_LEN: usize = {};", crate::qemu_test::MAX_FILTER_LEN),
            format!("\"{}\" => false,", probe_value(false)),
            format!("\"{}\" => true,", probe_value(true)),
        ] {
            assert!(testing.contains(&line), "kernel/src/testing.rs lacks `{line}`");
        }
    }

    /// A `Service` around `sh -c script` instead of QEMU (same pipes and readers as `spawn_service`), to test
    /// `wait_for`, `stop` and the kill on drop without booting anything.
    fn fake_service(script: &str) -> Service {
        fake_service_with(script, None)
    }

    /// `fake_service`, under `bounded` with `lifetime` if given (as `spawn_service` runs QEMU).
    fn fake_service_with(script: &str, lifetime: Option<Duration>) -> Service {
        static N: AtomicU32 = AtomicU32::new(0);
        let vars =
            target_dir().join(format!("fake-service-vars.{}.{}", process::id(), N.fetch_add(1, Ordering::Relaxed)));
        fs::write(&vars, b"").unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        if let Some(lifetime) = lifetime {
            command = bounded(&command, lifetime);
        }
        let mut vm = Vm { command, vars, _tap: None };
        let mut child = vm.command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let output = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        let pipes: [Box<dyn Read + Send>; 2] =
            [Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
        for mut pipe in pipes {
            let output = std::sync::Arc::clone(&output);
            readers.push(thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    output.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            }));
        }
        Service { child, output, readers, _vm: Some(vm) }
    }

    #[test]
    fn a_bounded_command_runs_under_timeout_in_our_process_group() {
        let mut qemu = Command::new("qemu-system-x86_64");
        qemu.args(["-m", "4G"]);
        let b = bounded(&qemu, Duration::from_secs(150));
        assert_eq!(b.get_program(), "timeout");
        let args: Vec<_> = b.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, ["--foreground", "--kill-after=5", "150s", "qemu-system-x86_64", "-m", "4G"]);
        assert_eq!(bounded(&qemu, Duration::from_millis(10)).get_args().nth(2).unwrap(), "1s", "0 s means no limit");
    }

    /// The command (QEMU's stand-in, its pid printed first) ends at its lifetime even if nobody stops the service:
    /// what keeps a QEMU from outliving a killed xtask.
    #[test]
    fn a_bounded_service_ends_at_its_lifetime_on_its_own() {
        let mut service = fake_service_with("echo pid $$; exec sleep 60", Some(Duration::from_secs(1)));
        let start = Instant::now();
        assert_eq!(service.wait_for("pid ", Duration::from_secs(10)), Wait::Found);
        let pid = inner_pid(&service);
        assert!(alive(pid));
        // `timeout` sends SIGTERM after 1 s and exits with 124.
        assert_eq!(service.wait_for("never printed", Duration::from_secs(10)), Wait::Exited(Some(124)));
        assert!(start.elapsed() < Duration::from_secs(5), "ran {:?}", start.elapsed());
        assert!(!alive(pid), "the command outlived its lifetime");
    }

    /// Stopping a bounded service ends the command under `timeout` too (a SIGKILL to `timeout` alone would orphan it).
    #[test]
    fn stopping_a_bounded_service_ends_the_command_under_timeout() {
        let mut service = fake_service_with("echo pid $$; exec sleep 60", Some(Duration::from_secs(60)));
        assert_eq!(service.wait_for("pid ", Duration::from_secs(10)), Wait::Found);
        let pid = inner_pid(&service);
        assert_ne!(pid, service.child.id(), "not under timeout");
        let start = Instant::now();
        drop(service);
        assert!(start.elapsed() < KILL_AFTER, "needed the SIGKILL fallback");
        // Reaped by `timeout` before it exits; give the kernel a moment to drop the /proc entry.
        let deadline = Instant::now() + Duration::from_secs(2);
        while alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!alive(pid), "the command under timeout outlived its service");
    }

    /// `crash` kills the command under `timeout` with SIGKILL (its TERM trap never runs) and returns its output.
    #[test]
    fn a_crashed_service_dies_by_sigkill() {
        let script = "trap 'echo got term; exit 0' TERM; echo pid $$; while :; do sleep 0.05; done";
        let mut service = fake_service_with(script, Some(Duration::from_secs(60)));
        assert_eq!(service.wait_for("pid ", Duration::from_secs(10)), Wait::Found);
        let pid = inner_pid(&service);
        let start = Instant::now();
        let output = String::from_utf8(service.crash()).unwrap();
        assert!(start.elapsed() < KILL_AFTER, "needed the SIGTERM fallback");
        assert!(output.contains("pid ") && !output.contains("got term"), "{output}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!alive(pid), "the command survived the crash");
    }

    /// The pid a fake service's script printed (`pid <n>` on its first line).
    fn inner_pid(service: &Service) -> u32 {
        let output = String::from_utf8(service.output()).unwrap();
        let start = output.find("pid ").unwrap() + 4;
        let line = &output[start..];
        let end = line.find('\n').unwrap_or(line.len());
        line[..end].trim().parse().unwrap()
    }

    /// Whether process `pid` still exists (a zombie counts: it was not reaped).
    fn alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn a_service_finds_its_marker_on_either_pipe_and_is_killed_and_reaped_on_drop() {
        for script in [
            "echo booting; sleep 0.2; echo 'echo: listening on 10.0.2.15:7'; exec sleep 60",
            "sleep 0.2; echo 'echo: listening on 10.0.2.15:7' >&2; exec sleep 60",
        ] {
            let mut service = fake_service(script);
            let pid = service.child.id();
            let vars = service._vm.as_ref().expect("a SifrDB VM").vars.clone();
            let start = Instant::now();
            assert_eq!(service.wait_for("echo: listening on 10.0.2.15:7", Duration::from_secs(10)), Wait::Found);
            assert!(start.elapsed() >= Duration::from_millis(150), "found before it was printed");
            assert!(alive(pid));
            drop(service);
            assert!(!alive(pid), "the child outlived its Service (killed but not reaped, or not killed)");
            assert!(!vars.exists(), "the VM's variable store was left behind");
        }
    }

    #[test]
    fn waiting_for_a_marker_that_never_comes_times_out_at_the_deadline_and_stop_kills() {
        // Exits on its own after 5 s: if the deadline were ignored, `wait_for` would report `Exited`, not hang.
        let mut service = fake_service("echo starting; exec sleep 5");
        let pid = service.child.id();
        let start = Instant::now();
        assert_eq!(service.wait_for("never printed", Duration::from_millis(300)), Wait::TimedOut);
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(3), "timed out after {took:?}");
        let output = service.stop();
        assert!(contains(&output, b"starting"), "stop lost the output");
        assert!(!alive(pid), "stop left the child running");
    }

    #[test]
    fn a_service_that_exits_first_reports_its_status_with_its_last_words() {
        let mut service = fake_service("echo 'qemu: Could not set up host forwarding rule' >&2; exit 3");
        assert_eq!(service.wait_for("echo: listening", Duration::from_secs(10)), Wait::Exited(Some(3)));
        // The readers were joined: the error message is there, as `e2e::boot` needs it.
        assert!(contains(&service.output(), b"host forwarding rule"));
        drop(service);
    }

    /// A panic in the code holding the service (a failed check) still kills QEMU: `Drop` runs on unwind.
    #[test]
    fn a_panic_while_serving_kills_the_child() {
        let service = fake_service("exec sleep 60");
        let pid = service.child.id();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _service = service;
            panic!("a check failed");
        }));
        assert!(r.is_err());
        assert!(!alive(pid), "the child survived a panic");
    }
}
