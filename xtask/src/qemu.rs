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
}

/// Boots `image` with serial (and the QEMU monitor, multiplexed) on stdio. Success when the user quits (exit 0) or the
/// kernel reports success.
pub fn run(image: &Path, opts: QemuOptions) -> Result<ExitCode> {
    let mut vm = Vm::new(image, opts, None)?;
    let status = vm.command.status().map_err(|e| format!("running qemu-system-x86_64: {e}"))?;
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

/// fw_cfg file that carries `qemu-test --filter` to the kernel (`kernel/src/testing.rs`, `TEST_FILTER_FILE`).
pub const TEST_FILTER_FW_CFG: &str = "opt/sifrdb/test-filter";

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
/// the kernel's test runner through fw_cfg. QEMU's stdout and stderr are captured (not printed), so concurrent runs
/// don't interleave their output.
pub fn run_test(image: &Path, opts: QemuOptions, filter: Option<&str>, timeout: Duration) -> Result<TestOutput> {
    let mut vm = Vm::new(image, opts, Some(TestArgs { filter }))?;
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
}

/// A QEMU command line plus this run's private OVMF variable store, deleted when the run is over (drop).
struct Vm {
    command: Command,
    vars: PathBuf,
}

impl Vm {
    /// `test`: a test run (gets the probe and, if any, the filter through fw_cfg); `None` for `run`.
    fn new(image: &Path, opts: QemuOptions, test: Option<TestArgs>) -> Result<Vm> {
        let (code, vars_template) = ovmf()?;
        user_networking()?;
        // OVMF writes to its variable store, so each run gets a fresh, writable copy of its own (see `vars_path`).
        remove_stale_vars(image);
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let vars = vars_path(image, process::id(), RUNS.fetch_add(1, Ordering::Relaxed));
        fs::copy(vars_template, &vars).map_err(|e| format!("copying OVMF vars to {}: {e}", vars.display()))?;
        // Owns `vars` from here on, so an early return below still deletes it.
        let mut vm = Vm { command: Command::new("qemu-system-x86_64"), vars };

        let forced = env::var(ACCEL_ENV).ok();
        let accel = choose_accel(forced.as_deref(), kvm_available())?;
        if accel == Accel::Tcg && forced.is_none() {
            eprintln!("xtask: /dev/kvm is not usable, falling back to TCG (slow)");
        }
        vm.command.args(qemu_args(accel, opts, code, &vm.vars, image, &nvme_image()?));
        if let Some(test) = test {
            vm.command.args(fw_cfg_string_args(TEST_PROBE_FW_CFG, probe_value(test.filter.is_some())));
            if let Some(filter) = test.filter {
                vm.command.args(fw_cfg_string_args(TEST_FILTER_FW_CFG, filter));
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

/// Size of the NVMe test disk (sparse: it takes no space until written, and with `snapshot=on` it never is).
const NVME_IMAGE_SIZE: u64 = 64 << 20;

/// The NVMe controller's backing image, `target/nvme-test.img`: 64 MiB of zeros, created on first use. Concurrent runs
/// stay safe: a missing or wrong-sized file is replaced by renaming a complete file of this process's own over it
/// (atomic; every candidate is identical zeros, and a QEMU that already opened the old file keeps it), and QEMU opens
/// it read-only (`snapshot=on`), so no run ever writes it.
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

/// The QEMU arguments shared by `run` and `qemu-test`.
fn qemu_args(accel: Accel, opts: QemuOptions, ovmf_code: &Path, vars: &Path, image: &Path, nvme: &Path) -> Vec<String> {
    let mut args: Vec<String> =
        ["-machine", "q35", "-m", "4G", "-smp", "4", "-display", "none", "-no-reboot"].map(str::to_owned).to_vec();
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
    // sits on bus 1), and a modern-only virtio-net device on QEMU user networking.
    args.push("-drive".to_owned());
    args.push(format!("if=none,id=nvm0,format=raw,snapshot=on,file={}", nvme.display()));
    args.extend(
        [
            "-device",
            "pcie-root-port,id=rp0,bus=pcie.0,chassis=1,slot=1",
            "-device",
            "nvme,serial=sifr0,drive=nvm0,bus=rp0",
            "-netdev",
            "user,id=n0",
            "-device",
            "virtio-net-pci,netdev=n0,disable-legacy=on",
        ]
        .map(str::to_owned),
    );
    args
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
        let opts = QemuOptions { no_x2apic: true };
        assert_eq!(Accel::Kvm.cpu(opts), "host,+invtsc,-x2apic");
        assert_eq!(Accel::Tcg.cpu(opts), "max,-x2apic");
    }

    #[test]
    fn command_line() {
        let args = qemu_args(
            Accel::Kvm,
            QemuOptions { no_x2apic: true },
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
             -netdev user,id=n0 -device virtio-net-pci,netdev=n0,disable-legacy=on"
        );
        let default = qemu_args(
            Accel::Tcg,
            QemuOptions::default(),
            Path::new("c"),
            Path::new("v"),
            Path::new("i"),
            Path::new("n"),
        );
        assert!(default.join(" ").contains("-accel tcg -cpu max -drive"));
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
        for name in [TEST_FILTER_FW_CFG, TEST_PROBE_FW_CFG] {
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
            format!("pub const MAX_FILTER_LEN: usize = {};", crate::qemu_test::MAX_FILTER_LEN),
            format!("\"{}\" => false,", probe_value(false)),
            format!("\"{}\" => true,", probe_value(true)),
        ] {
            assert!(testing.contains(&line), "kernel/src/testing.rs lacks `{line}`");
        }
    }
}
