//! The wall clock (roadmap 8.2b, ADR 0013 "Clock"): Unix time, for key expiry.
//!
//! Wall time = a reading at boot + the monotonic clock since ([`super::now`]), so it never goes back while running
//! and costs no more than `now()`: [`init`] stores the base (Unix nanoseconds at `now() == 0`) once, on the boot CPU,
//! before any other core starts; afterwards it is only read. The host's clock is not followed after boot (no NTP): the
//! drift is that of the TSC frequency `time::init` found. A VM that is paused or migrated keeps or jumps its TSC as
//! the hypervisor decides; nothing here corrects that.
//!
//! The reading comes from the first source that gives a plausible time (the rule and the window are
//! `timeconv::wall::choose`):
//! 1. **KVM's wall clock**, when CPUID says the hypervisor is KVM and offers it (`timeconv::pvclock::kvm_clock_leaf`;
//!    never by trying the MSRs: KVM raises #GP on a hidden one, QEMU's TCG ignores the write). The hypervisor writes
//!    two structures into a buffer of ours: the wall-clock time at which the VM's system time was 0
//!    (`MSR_KVM_WALL_CLOCK_NEW`) and that system time at a TSC value of this vCPU with its scale
//!    (`MSR_KVM_SYSTEM_TIME_NEW`). One TSC reading gives both the system time and our monotonic time, so the base is
//!    `wall + system_time(tsc) - now(tsc)` with no gap between two readings. The system-time structure is switched
//!    off again right after: the hypervisor then stops writing to the buffer.
//! 2. **The CMOS RTC** (ports 0x70/0x71; whole seconds, taken as UTC), unless the FADT says there is none. It is
//!    always read when present: a plausible RTC more than two minutes from a plausible KVM value gets a warning (and
//!    KVM's is kept). Its base is only ever late: by the part of the second the RTC does not show and the time the
//!    read took, and under QEMU by up to another second (its RTC counts whole seconds from the moment QEMU started).
//!
//! Without a usable source `init` fails the boot: a database with expiries must not run on a made-up time.

use core::{
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use raw_cpuid::native_cpuid::cpuid_count;
use spin::Once;
use timeconv::{
    civil::DateTime,
    pvclock::{self, VcpuTime, WallClock},
    rtc, wall as rule,
};
use x86_64::{
    VirtAddr,
    instructions::{interrupts::without_interrupts, port::Port},
    registers::model_specific::Msr,
};

pub use timeconv::wall::Source;

use super::{Duration, Instant};
use crate::{acpi, memory::vmm};

/// Unix nanoseconds at `time::now() == 0`. Written once by [`init`] on the boot CPU before any other core runs, then
/// only read (a relaxed atomic compiles to a plain load); on its own cache line, like the TSC parameters next to
/// which it is read.
#[repr(C, align(64))]
struct Base {
    ns: AtomicU64,
}

static BASE: Base = Base { ns: AtomicU64::new(0) };
static SOURCE: Once<Source> = Once::new();

/// Reads the wall clock (module docs), stores the base and logs the time. Call once on the boot CPU after
/// `time::init` and `memory::init` (the KVM buffer's physical address comes from the page tables), before any other
/// core starts.
pub fn init() -> Result<(), &'static str> {
    if super::tsc_hz() == 0 {
        return Err("time::wall::init before time::init");
    }
    if SOURCE.get().is_some() {
        return Err("time::wall::init called twice");
    }
    let kvm = kvm_base();
    if kvm.is_none() && kvm_offered() {
        warn!("time: the hypervisor offers KVM's wall clock, but reading it failed");
    }
    let choice = decide(kvm, rtc_base())?;
    BASE.ns.store(choice.base_ns, Ordering::Relaxed);
    SOURCE.call_once(|| choice.source);
    let ms = wall_ms();
    // `cargo xtask e2e` parses this line (`xtask/src/e2e.rs`, `parse_wall_clock`).
    info!("time: wall clock {ms} ms ({} UTC) from {}", DateTime::from_unix_secs(ms / 1000), choice.source.name());
    Ok(())
}

/// Why [`init`] fails the boot when neither source gave a plausible time.
const NO_SOURCE: &str = "no usable wall clock: neither KVM's nor the CMOS RTC gave a time";

/// Which of the two readings (bases, `None`: the source is absent or its read failed) the wall clock runs on
/// (`timeconv::wall::choose`), with a warning for every reading that is not believed; an error when none is left.
/// Touches no hardware and no state: `init` reads, this decides.
fn decide(kvm: Option<u64>, rtc: Option<u64>) -> Result<rule::Choice, &'static str> {
    for (source, base) in [(Source::Kvm, kvm), (Source::Rtc, rtc)] {
        if let Some(ns) = base.filter(|&ns| !rule::plausible(ns)) {
            warn!(
                "time: the {} wall clock reads {} ms since 1970 ({} UTC): not plausible, ignored",
                source.name(),
                ns / 1_000_000,
                DateTime::from_unix_secs(ns / 1_000_000_000)
            );
        }
    }
    let choice = rule::choose(kvm, rtc).ok_or(NO_SOURCE)?;
    if let (true, Some(kvm), Some(rtc)) = (choice.disagree, kvm, rtc) {
        warn!(
            "time: the wall clocks disagree: KVM {} ms ({} UTC), RTC {} ms ({} UTC); using KVM's (is the RTC in local \
             time?)",
            kvm / 1_000_000,
            DateTime::from_unix_secs(kvm / 1_000_000_000),
            rtc / 1_000_000,
            DateTime::from_unix_secs(rtc / 1_000_000_000)
        );
    }
    Ok(choice)
}

/// Milliseconds since the Unix epoch, now: the base plus [`super::now`]. Monotonic on a core, comparable across
/// cores as far as `now()` is. Hot-path cost: `now()`, one more load, an add and a division by a constant (a multiply).
/// Before [`init`] the base is 0 (the time since boot).
///
/// Commands do not call this: they use the per-core time cached once per reactor pass (`reactor::now_ms`).
#[inline]
pub fn wall_ms() -> u64 {
    wall_ms_at(super::now())
}

/// [`wall_ms`] at the monotonic time `now` (a reading of [`super::now`]).
#[inline(always)]
pub(crate) fn wall_ms_at(now: Instant) -> u64 {
    let ms = rule::unix_ms(BASE.ns.load(Ordering::Relaxed), now.as_nanos());
    #[cfg(test)]
    let ms = ms + TEST_ADVANCE_MS.load(Ordering::Relaxed);
    ms
}

/// The inverse of [`wall_ms_at`]: the first instant of the monotonic clock at which the wall clock reads `ms` (Unix
/// milliseconds) or later; the clock's start when it already does. `None`: it never will (`ms` is past the year
/// 2554). For a timer that waits for a wall-clock time (`reactor::sleep_until`); once it has passed, a cached time
/// refreshed from a reading at or after it (`reactor::now_ms`) is `ms` or later.
#[inline]
pub(crate) fn instant_of_ms(ms: u64) -> Option<Instant> {
    // The tests' advance is added to what the clock reads, so the base's clock has to reach that much less (an
    // advance made later moves the instant: whoever holds one asks again).
    #[cfg(test)]
    let ms = ms.saturating_sub(TEST_ADVANCE_MS.load(Ordering::Relaxed));
    rule::mono_of_unix_ms(BASE.ns.load(Ordering::Relaxed), ms).map(Instant::from_nanos)
}

/// Test hook: milliseconds the tests moved the wall clock ahead ([`advance_for_test`]), added by [`wall_ms_at`], so
/// the clock and every core's cached time (`reactor::now_ms`, refreshed from it) move together and the cached time
/// is still never ahead of the clock. Only raised. Not in a non-test build.
#[cfg(test)]
static TEST_ADVANCE_MS: AtomicU64 = AtomicU64::new(0);

/// Test hook: moves the wall clock `ms` ahead, for every core and for good (a key's expiry passes without waiting
/// for it); returns the total so far. A core sees it at its next refresh of the cached time: its next pass, a
/// `block_on` poll, or `reactor::refresh_now`.
#[cfg(test)]
pub(crate) fn advance_for_test(ms: u64) -> u64 {
    TEST_ADVANCE_MS.fetch_add(ms, Ordering::SeqCst) + ms
}

/// Where [`init`] took the time from; `None` before it.
pub fn source() -> Option<Source> {
    SOURCE.get().copied()
}

// ---------------------------------------------------------------------------------------------------------------------
// KVM

/// Offset of the system-time structure (`pvclock_vcpu_time_info`, 32 bytes) in [`PvBuffer`].
const TIME_AT: usize = 0;
/// Offset of the wall-clock structure (`pvclock_wall_clock`, 12 bytes) in [`PvBuffer`].
const WALL_AT: usize = 32;
const PV_BUFFER_SIZE: usize = 64;
const _: () = assert!(TIME_AT + VcpuTime::SIZE <= WALL_AT && WALL_AT + WallClock::SIZE <= PV_BUFFER_SIZE);
const _: () = assert!(WALL_AT.is_multiple_of(4), "MSR_KVM_WALL_CLOCK_NEW takes a 4-byte aligned address");

/// The memory the hypervisor writes its two clock structures into. 64 bytes aligned to 64: it cannot cross a 4 KiB
/// page (KVM then fails the activation without a word), and bit 0 of its address is free for the enable bit.
///
/// The hypervisor writes it behind the compiler's back, so it is never reached through a reference: only through raw
/// pointers from the `UnsafeCell`, with volatile accesses, and only by the holder of the [`PvGuard`].
#[repr(C, align(64))]
struct PvBuffer(UnsafeCell<[u8; PV_BUFFER_SIZE]>);

// SAFETY: the cell is private to this module and its bytes are reached only through the methods of a `PvGuard`, of
// which there is at most one at a time (`PV_BUSY`): one core at a time, with raw pointers and volatile accesses (the
// hypervisor writes the bytes too). No reference to the contents is ever made.
unsafe impl Sync for PvBuffer {}

static PV_BUFFER: PvBuffer = PvBuffer(UnsafeCell::new([0; PV_BUFFER_SIZE]));
/// Set while a [`PvGuard`] exists: `init` on the boot CPU alone, later only tests.
static PV_BUSY: AtomicBool = AtomicBool::new(false);

/// The exclusive use of [`PV_BUFFER`] among this kernel's cores: [`PV_BUSY`] taken, released when dropped. Every
/// access to the buffer's bytes is a method of it.
struct PvGuard(());

impl PvGuard {
    /// `None` while another guard exists. Not a lock: nothing waits for it.
    fn take() -> Option<PvGuard> {
        // Not `then_some`: a guard built for a refused take would release the holder's claim when dropped.
        if PV_BUSY.swap(true, Ordering::Acquire) { None } else { Some(PvGuard(())) }
    }

    /// The version of the structure at offset `at` (0 or 32) of the buffer, in one access.
    fn version(&self, at: usize) -> u32 {
        assert!(at.is_multiple_of(4) && at + 4 <= PV_BUFFER_SIZE);
        // SAFETY: four bytes inside the 64-byte static, aligned (the buffer to 64, `at` to 4; asserted); no other
        // core accesses them (`self` is the only guard); volatile because the hypervisor writes them.
        unsafe { ptr::read_volatile(PV_BUFFER.0.get().cast::<u8>().add(at).cast::<u32>()) }
    }

    /// `N` bytes of the buffer from offset `at`.
    fn bytes<const N: usize>(&self, at: usize) -> [u8; N] {
        assert!(at + N <= PV_BUFFER_SIZE);
        let mut bytes = [0; N];
        for (i, byte) in bytes.iter_mut().enumerate() {
            // SAFETY: inside the 64-byte static (asserted); no other core accesses it (`self` is the only guard);
            // volatile because the hypervisor writes it.
            *byte = unsafe { ptr::read_volatile(PV_BUFFER.0.get().cast::<u8>().add(at + i)) };
        }
        bytes
    }

    /// Writes `bytes` at offset `at` of the buffer. For when the hypervisor is not writing it: the system-time
    /// structure is off (never switched on, or switched off at the end of the last use), and the wall-clock
    /// structure is written only inside a WRMSR of ours or when the host restores that MSR (after a migration or a
    /// snapshot load). A write that met one of the host's would cost a reading (its version check, or a base `decide`
    /// refuses), not memory safety: both sides write plain bytes, ours volatile.
    fn write(&self, at: usize, bytes: &[u8]) {
        assert!(at + bytes.len() <= PV_BUFFER_SIZE);
        for (i, &byte) in bytes.iter().enumerate() {
            // SAFETY: inside the 64-byte static (asserted); no other core accesses it (`self` is the only guard);
            // volatile because the hypervisor reads and writes the buffer behind the compiler's back.
            unsafe { ptr::write_volatile(PV_BUFFER.0.get().cast::<u8>().add(at + i), byte) };
        }
    }
}

impl Drop for PvGuard {
    fn drop(&mut self) {
        PV_BUSY.store(false, Ordering::Release);
    }
}

/// Most readings of a structure whose version keeps changing before the source counts as failed (in practice the
/// first is stable: the hypervisor writes only while this vCPU is not running).
const VERSION_TRIES: usize = 1000;

/// Whether the hypervisor is KVM and offers the clock MSRs: by CPUID alone.
fn kvm_offered() -> bool {
    // Leaves 0x400000xx mean something only with CPUID.1:ECX[31] set (`ClockFeatures::hypervisor`).
    super::features().is_some_and(|f| f.hypervisor.is_some())
        && pvclock::kvm_clock_leaf(|leaf| {
            let r = cpuid_count(leaf, 0);
            [r.eax, r.ebx, r.ecx, r.edx]
        })
        .is_some()
}

/// The base (Unix nanoseconds at `now() == 0`) from KVM's wall clock, read on this vCPU; `None` if the hypervisor
/// does not offer it ([`kvm_offered`]: on another one the WRMSRs fault or do nothing, so none is tried) or any step
/// fails (the buffer in use by another core, structures the hypervisor did not fill or keeps rewriting, arithmetic
/// that does not fit). Leaves the system-time structure switched off.
fn kvm_base() -> Option<u64> {
    if !kvm_offered() {
        return None;
    }
    let guard = PvGuard::take()?;
    let phys = vmm::translate(VirtAddr::from_ptr(PV_BUFFER.0.get()))?.0.as_u64();
    guard.write(0, &[0; PV_BUFFER_SIZE]);
    // SAFETY: `kvm_offered` (checked above): the hypervisor implements both MSRs (`KVM_FEATURE_CLOCKSOURCE2`). They
    // make it write 32 bytes at `phys` (now and before later entries of this vCPU, until the 0 below) and 12 bytes at
    // `phys + 32` (before the WRMSR returns, and again if the host restores the MSR, e.g. after a migration): both
    // inside `PV_BUFFER`, which is a static (mapped for good, never moved), does not cross a page, and is accessed
    // only with volatile reads and writes of bytes that are valid whatever they hold.
    unsafe {
        Msr::new(pvclock::MSR_KVM_SYSTEM_TIME_NEW).write(phys | pvclock::SYSTEM_TIME_ENABLE);
        Msr::new(pvclock::MSR_KVM_WALL_CLOCK_NEW).write(phys + WALL_AT as u64);
    }
    let base = read_pvclock(&guard);
    // On every path: the hypervisor stops writing the system time to the buffer.
    // SAFETY: as above; 0 switches this vCPU's system-time structure off.
    unsafe { Msr::new(pvclock::MSR_KVM_SYSTEM_TIME_NEW).write(0) };
    base
}

/// The base from the two filled structures.
fn read_pvclock(buffer: &PvGuard) -> Option<u64> {
    // The TSC is read inside the version loop: the scale that is applied to it is the one that was current when it
    // was read. The same reading gives our monotonic time.
    let (time, tsc) = read_stable(buffer, TIME_AT, || {
        let time = VcpuTime::decode(&buffer.bytes(TIME_AT));
        (time, super::tsc::read())
    })?;
    let wall = read_stable(buffer, WALL_AT, || WallClock::decode(&buffer.bytes(WALL_AT)))?;
    // Version 0 (or a multiplier of 0): the hypervisor never wrote the structure.
    if !time.is_valid() || wall.version == 0 {
        return None;
    }
    pvclock::base_ns(wall, time.system_ns(tsc)?, super::at_tsc(tsc).as_nanos())
}

/// `read()` between two readings of the version at offset `at` of the buffer that agree and are even (the pvclock
/// version protocol), retried up to [`VERSION_TRIES`] times.
fn read_stable<T>(buffer: &PvGuard, at: usize, mut read: impl FnMut() -> T) -> Option<T> {
    for _ in 0..VERSION_TRIES {
        let before = buffer.version(at);
        let value = read();
        if pvclock::stable(before, buffer.version(at)) {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}

// ---------------------------------------------------------------------------------------------------------------------
// CMOS RTC

/// The RTC's index port (bit 7: NMI mask) and data port.
const CMOS_INDEX: u16 = 0x70;
const CMOS_DATA: u16 = 0x71;

/// The pause after finding an update in progress.
const RTC_UPDATE_RECHECK: Duration = Duration::from_nanos(rtc::UPDATE_RECHECK_NS);

/// CMOS register `index`.
///
/// The index port cannot be read back, so bit 7 (the NMI mask) cannot be preserved: it is written as 0, NMIs
/// enabled, as Linux's `CMOS_READ` does. This kernel has no NMI source that depends on the mask.
///
/// # Safety
///
/// The machine has a CMOS RTC at ports 0x70/0x71 (`acpi::cmos_rtc().present`), and nothing else uses the two ports
/// between the write and the read: interrupts off, and no other core in this function (boot, or a test on the boot
/// CPU).
unsafe fn cmos_read(index: u8) -> u8 {
    // SAFETY: the caller's contract: the ports are the CMOS RTC's index and data ports, and the pair runs unbroken.
    // Selecting a register and reading it changes no device state (the registers read here are not read-to-clear) and
    // touches no memory.
    unsafe {
        Port::<u8>::new(CMOS_INDEX).write(index & rtc::MAX_INDEX);
        Port::<u8>::new(CMOS_DATA).read()
    }
}

/// The base (Unix nanoseconds at `now() == 0`) from the CMOS RTC; `None` if the FADT says there is none, no stable
/// read came within the bounds of `rtc::Reader` (100 ms and 1000 tries), or the registers do not hold a time
/// (`rtc::decode`). Boot CPU only (the ports are not shared with another core: [`cmos_read`]).
fn rtc_base() -> Option<u64> {
    let info = acpi::cmos_rtc();
    if !info.present {
        return None;
    }
    let mut reader = rtc::Reader::new(info.century_index, super::now().as_nanos());
    loop {
        // Interrupts off around one attempt: nothing comes between an index write and its data read, and no handler
        // stretches the attempt over an update. The clock is read after the attempt's last check.
        let step = without_interrupts(|| {
            // SAFETY: the FADT says the RTC is present (checked above); interrupts are off, and only this core reads
            // the RTC (the function's contract).
            reader.step(|index| unsafe { cmos_read(index) }, || super::now().as_nanos())
        });
        match step {
            rtc::Step::Done(raw, mono_ns) => {
                return rtc::decode(raw).and_then(|secs| rule::base_from_secs(secs, mono_ns));
            }
            rtc::Step::Wait => super::busy_wait(RTC_UPDATE_RECHECK),
            rtc::Step::Again => core::hint::spin_loop(),
            rtc::Step::GiveUp => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    //! In-QEMU tests of the wall clock. Under KVM both sources exist and are compared; under TCG
    //! (`SIFRDB_ACCEL=tcg`) only the RTC, and the KVM tests say that they skipped. The host's time is not known in
    //! here: `cargo xtask e2e` compares the boot line with it.

    use super::*;
    use crate::time::{busy_wait, now};

    /// The versions of the two structures in the buffer, which must be free.
    fn versions() -> (u32, u32) {
        let buffer = PvGuard::take().expect("the pvclock buffer is in use");
        (buffer.version(TIME_AT), buffer.version(WALL_AT))
    }

    /// Signed `a - b` in microseconds.
    fn diff_us(a: u64, b: u64) -> i64 {
        (a as i128 - b as i128) as i64 / 1_000
    }

    #[test_case]
    fn wall_clock_is_plausible_and_from_the_source_cpuid_selects() {
        let source = source().expect("time::wall::init did not run");
        let ms = wall_ms();
        assert!(ms != 0, "the wall clock is 0");
        assert!(rule::plausible(ms * 1_000_000), "wall clock {ms} ms is outside 2020..2200");
        let base = BASE.ns.load(Ordering::Relaxed);
        assert!(rule::plausible(base), "the base {base} ns is outside 2020..2200");
        // The wall clock at boot is not before the base, and the cached time starts from it.
        assert!(ms >= base / 1_000_000);
        if kvm_offered() {
            // KVM's value is used whenever it is plausible; a fallback to the RTC under KVM would be worth a look.
            assert_eq!(source, Source::Kvm, "KVM offers its wall clock but the RTC was used");
        } else {
            assert_eq!(source, Source::Rtc);
        }
        info!("    wall clock {ms} ms ({} UTC) from {}", DateTime::from_unix_secs(ms / 1000), source.name());
    }

    /// `wall_ms` is the base plus `now()`: over a 20 ms wait it advances by that wait (whole milliseconds, so within
    /// one), it never goes back over many reads, and `wall_ms_at` of one reading is exact.
    #[test_case]
    fn wall_ms_advances_with_the_monotonic_clock() {
        let base = BASE.ns.load(Ordering::Relaxed);
        let (t0, w0) = (now(), wall_ms());
        busy_wait(Duration::from_millis(20));
        let (w1, t1) = (wall_ms(), now());
        // `w0` was read after `t0` and `w1` before `t1`: the wall clock advanced by no more than the monotonic one
        // (plus the millisecond it rounds to), and by at least the wait.
        let mono_ms = (t1 - t0).as_nanos().div_ceil(1_000_000) as u64;
        assert!(w1 - w0 >= 20, "the wall clock advanced {} ms over a 20 ms wait", w1 - w0);
        assert!(w1 - w0 <= mono_ms + 1, "the wall clock advanced {} ms, the monotonic clock {mono_ms} ms", w1 - w0);
        let mut prev = wall_ms();
        for i in 0..100_000 {
            let w = wall_ms();
            assert!(w >= prev, "wall_ms went back at read {i}: {prev} -> {w}");
            prev = w;
        }
        // Tests that ran before may have moved the clock ahead (`advance_for_test`): a constant here.
        let ahead = TEST_ADVANCE_MS.load(Ordering::Relaxed);
        let t = now();
        assert_eq!(wall_ms_at(t), (base + t.as_nanos()) / 1_000_000 + ahead);
        assert_eq!(wall_ms_at(Instant::ZERO), base / 1_000_000 + ahead);
        assert!(wall_ms_at(t + Duration::from_secs(3600)) - wall_ms_at(t) == 3_600_000);
    }

    /// `instant_of_ms` is the inverse of `wall_ms_at`, with the tests' clock advance in it: the wall clock reads the
    /// time at the instant returned and a millisecond less one nanosecond before; a time already showing gives an
    /// instant not after now; one the clock never reaches gives `None`; and an advance made afterwards brings the
    /// instant that much closer.
    #[test_case]
    fn wall_instant_of_ms_is_the_first_instant_at_which_the_clock_reads_the_time() {
        // Not vacuous when no test before this one moved the clock.
        advance_for_test(5_000);
        let t = now();
        let ms = wall_ms_at(t);
        for ahead in [1, 2, 999, 60_000, 3_600_000] {
            let at = instant_of_ms(ms + ahead).expect("a time an hour ahead is reached");
            assert!(at > t, "{ahead} ms ahead is at {at:?}, not after {t:?}");
            assert!(at.as_nanos() - t.as_nanos() <= ahead * 1_000_000, "{ahead} ms ahead is further than that");
            assert_eq!(wall_ms_at(at), ms + ahead, "{ahead} ms ahead");
            assert_eq!(wall_ms_at(Instant::from_nanos(at.as_nanos() - 1)), ms + ahead - 1, "not the first instant");
        }
        for past in [ms, ms - 1, ms - 4_000] {
            let at = instant_of_ms(past).expect("a time already showing");
            assert!(at <= t && wall_ms_at(at) >= past, "{past}: {at:?}");
        }
        assert_eq!(instant_of_ms(0), Some(Instant::from_nanos(0)));
        assert_eq!(instant_of_ms(u64::MAX), None);
        assert_eq!(instant_of_ms(u64::MAX / 1_000_000 + 1 + TEST_ADVANCE_MS.load(Ordering::Relaxed)), None);
        let before = instant_of_ms(ms + 10_000).expect("ten seconds ahead");
        advance_for_test(2_000);
        let after = instant_of_ms(ms + 10_000).expect("ten seconds ahead");
        assert_eq!(before.as_nanos() - after.as_nanos(), 2_000_000_000, "the advance did not move the instant");
        assert_eq!(wall_ms_at(after), ms + 10_000);
    }

    /// The base is on its own cache line, and the buffer the hypervisor writes cannot cross a page.
    #[test_case]
    fn wall_statics_have_the_layout_the_hardware_and_the_hot_path_need() {
        assert_eq!(align_of::<Base>(), 64);
        assert_eq!(size_of::<Base>(), 64);
        assert_eq!((&raw const BASE) as usize % 64, 0);
        assert_eq!(size_of::<PvBuffer>(), 64);
        let buffer = PV_BUFFER.0.get() as usize;
        assert_eq!(buffer % 64, 0);
        assert_eq!(buffer / 4096, (buffer + PV_BUFFER_SIZE - 1) / 4096, "the pvclock buffer crosses a page");
        let (phys, _) = vmm::translate(VirtAddr::new(buffer as u64)).expect("the pvclock buffer is not mapped");
        assert_eq!(phys.as_u64() % 64, 0, "bit 0 of the buffer's physical address must be free");
    }

    /// Two independent sources: KVM's wall clock and the RTC. The RTC's base is only ever late, by under 2 s under
    /// QEMU (module docs) plus its read; the bound is 3 s. The difference is logged (the notes quote it).
    #[test_case]
    fn wall_kvm_and_rtc_agree() {
        let rtc = rtc_base();
        if !kvm_offered() {
            let rtc = rtc.expect("no KVM clock and no RTC: init should have failed");
            let base = BASE.ns.load(Ordering::Relaxed);
            let moved = diff_us(rtc, base);
            info!(
                "    no KVM wall clock here (not KVM): skipped; the RTC read again is {moved} us from the base in use"
            );
            // The RTC read again gives the base in use, within its resolution (both late by 0..2 s).
            assert!(
                rtc.abs_diff(base) < 3_000_000_000,
                "a second RTC read is {} us from the first",
                diff_us(rtc, base)
            );
            return;
        }
        let kvm = kvm_base().expect("KVM offers its wall clock, but reading it failed");
        let rtc = rtc.expect("QEMU has a CMOS RTC, but reading it failed");
        info!("    KVM base - RTC base = {} us (the RTC is late by up to 2 s)", diff_us(kvm, rtc));
        assert!(rule::plausible(kvm) && rule::plausible(rtc), "KVM {kvm} ns, RTC {rtc} ns");
        assert!(kvm.abs_diff(rtc) < 3_000_000_000, "KVM and the RTC differ by {} us", diff_us(kvm, rtc));
        assert!(kvm + 500_000_000 > rtc, "the RTC is ahead of KVM by {} us: it can only be late", diff_us(rtc, kvm));
    }

    /// KVM readings a second and more after boot against the base in use: the difference is how far the monotonic
    /// clock (the TSC at the frequency `time::init` found) has drifted from kvmclock, which follows the host's clock.
    /// The rate comes from two readings 250 ms apart. Logged (the notes quote it); asserted loosely.
    #[test_case]
    fn wall_second_kvm_reading_is_close_to_the_first() {
        if !kvm_offered() {
            info!("    no KVM wall clock here (not KVM): skipped");
            return;
        }
        while now().as_nanos() < 1_000_000_000 {
            core::hint::spin_loop();
        }
        let base = BASE.ns.load(Ordering::Relaxed);
        let (at_first, first) = (now(), kvm_base().expect("reading KVM's wall clock again failed"));
        let again = kvm_base().expect("reading KVM's wall clock a third time failed");
        busy_wait(Duration::from_millis(250));
        let (at_second, second) = (now(), kvm_base().expect("reading KVM's wall clock a fourth time failed"));
        let apart = (at_second - at_first).as_nanos() as i128;
        info!(
            "    KVM base read {:?} after boot: {} ns from the one in use; again at once: {} ns further; {:?} later: \
             {} ns further ({} ppb)",
            Duration::from_nanos(at_first.as_nanos()),
            first as i128 - base as i128,
            again as i128 - first as i128,
            at_second - at_first,
            second as i128 - first as i128,
            (second as i128 - first as i128) * 1_000_000_000 / apart
        );
        for reading in [first, again, second] {
            assert!(reading.abs_diff(base) < 1_000_000_000, "the wall clock drifted {} us", diff_us(reading, base));
        }
        // The readings must not have changed the clock in use.
        assert_eq!(BASE.ns.load(Ordering::Relaxed), base);
    }

    /// After `init` (and after every later reading) the hypervisor no longer writes to the buffer: the system-time MSR
    /// reads 0, and the buffer's system-time version does not move.
    #[test_case]
    fn wall_kvm_system_time_is_switched_off_after_a_reading() {
        if !kvm_offered() {
            info!("    no KVM wall clock here (not KVM): skipped");
            return;
        }
        // SAFETY: `kvm_offered`: KVM implements the MSR, and lets a guest it offers the clock to read it back.
        let msr = unsafe { Msr::new(pvclock::MSR_KVM_SYSTEM_TIME_NEW).read() };
        assert_eq!(msr, 0, "MSR_KVM_SYSTEM_TIME_NEW is still enabled after init");
        kvm_base().expect("reading KVM's wall clock failed");
        // SAFETY: as above.
        let msr = unsafe { Msr::new(pvclock::MSR_KVM_SYSTEM_TIME_NEW).read() };
        assert_eq!(msr, 0, "MSR_KVM_SYSTEM_TIME_NEW is still enabled after a reading");
        // The reading filled both structures (even, nonzero versions), and nothing rewrites them afterwards.
        let (time, wall) = versions();
        assert!(time != 0 && time % 2 == 0 && wall != 0 && wall % 2 == 0, "versions {time} and {wall}");
        busy_wait(Duration::from_millis(20));
        assert_eq!(versions(), (time, wall));
        assert!(!PV_BUSY.load(Ordering::Relaxed));
    }

    /// A second `init` is refused before it touches a source, and leaves the clock in use alone.
    #[test_case]
    fn wall_init_twice_is_refused_and_changes_nothing() {
        let (base, from) = (BASE.ns.load(Ordering::Relaxed), source());
        assert!(from.is_some(), "time::wall::init did not run");
        let (time, wall) = versions();
        assert_eq!(init(), Err("time::wall::init called twice"));
        assert_eq!(BASE.ns.load(Ordering::Relaxed), base);
        assert_eq!(source(), from);
        // It did not get as far as a reading (which zeroes and refills the buffer).
        assert_eq!(versions(), (time, wall));
        assert!(!PV_BUSY.load(Ordering::Relaxed));
    }

    /// The pvclock buffer for a test that plays the hypervisor: the `PvGuard` held (as `kvm_base` holds it), the bytes
    /// written through it. Dropped: the buffer is zero again and free.
    ///
    /// Isolation: the tests run one after another on the boot CPU, no other core touches the buffer, and the real
    /// hypervisor does not write it (the system-time MSR is 0 outside `kvm_base`, which
    /// `wall_kvm_system_time_is_switched_off_after_a_reading` checks; TCG never writes it). `kvm_base` zeroes the
    /// buffer itself before every use.
    struct FakeHypervisor(PvGuard);

    impl FakeHypervisor {
        fn take() -> FakeHypervisor {
            let fake = FakeHypervisor(PvGuard::take().expect("the pvclock buffer is in use"));
            fake.write(0, &[0; PV_BUFFER_SIZE]);
            fake
        }

        fn write(&self, at: usize, bytes: &[u8]) {
            self.0.write(at, bytes);
        }

        fn version(&self, at: usize) -> u32 {
            self.0.version(at)
        }

        fn set_version(&self, at: usize, version: u32) {
            self.write(at, &version.to_le_bytes());
        }

        /// A `pvclock_vcpu_time_info` at its place in the buffer.
        fn set_time(&self, version: u32, tsc_timestamp: u64, system_time: u64, mul: u32, shift: i8) {
            let mut b = [0xEE; VcpuTime::SIZE]; // The padding is not zero: nothing may read it.
            b[0..4].copy_from_slice(&version.to_le_bytes());
            b[8..16].copy_from_slice(&tsc_timestamp.to_le_bytes());
            b[16..24].copy_from_slice(&system_time.to_le_bytes());
            b[24..28].copy_from_slice(&mul.to_le_bytes());
            b[28] = shift as u8;
            b[29] = 0;
            self.write(TIME_AT, &b);
        }

        /// A `pvclock_wall_clock` at its place in the buffer.
        fn set_wall(&self, version: u32, sec: u32, nsec: u32) {
            let mut b = [0; WallClock::SIZE];
            b[0..4].copy_from_slice(&version.to_le_bytes());
            b[4..8].copy_from_slice(&sec.to_le_bytes());
            b[8..12].copy_from_slice(&nsec.to_le_bytes());
            self.write(WALL_AT, &b);
        }
    }

    impl Drop for FakeHypervisor {
        fn drop(&mut self) {
            // The guard, dropped after this, frees the buffer.
            self.write(0, &[0; PV_BUFFER_SIZE]);
        }
    }

    /// The version protocol against a hypervisor that writes while the guest reads: a reading between two different
    /// or odd versions is thrown away and taken again; one that never settles fails after exactly `VERSION_TRIES`
    /// readings (the source failed; `init` goes on to the RTC).
    #[test_case]
    fn wall_version_protocol_retries_a_torn_reading_and_gives_up_after_the_bound() {
        let hv = FakeHypervisor::take();
        // Stable at once: one reading.
        hv.set_version(TIME_AT, 2);
        let mut calls = 0;
        assert_eq!(read_stable(&hv.0, TIME_AT, || calls += 1), Some(()));
        assert_eq!(calls, 1);

        // The hypervisor updates the structure during each of the first three readings: the fourth is the one taken.
        let mut calls = 0u32;
        let got = read_stable(&hv.0, TIME_AT, || {
            calls += 1;
            if calls <= 3 {
                hv.set_version(TIME_AT, hv.version(TIME_AT) + 2);
            }
            calls
        });
        assert_eq!(got, Some(4), "a reading torn by an update was returned");
        assert_eq!(hv.version(TIME_AT), 8);

        // An odd version (a write in progress) that ends during the fifth reading: that reading began under the odd
        // version and does not count; the sixth does.
        hv.set_version(TIME_AT, 9);
        let mut calls = 0u32;
        let got = read_stable(&hv.0, TIME_AT, || {
            calls += 1;
            if calls == 5 {
                hv.set_version(TIME_AT, 10);
            }
            calls
        });
        assert_eq!(got, Some(6), "a reading that began during a write was returned");

        // A write that begins during the reading (even before, odd after).
        hv.set_version(TIME_AT, 10);
        let mut calls = 0u32;
        let got = read_stable(&hv.0, TIME_AT, || {
            calls += 1;
            hv.set_version(TIME_AT, if calls == 1 { 11 } else { 12 });
            calls
        });
        assert_eq!(got, Some(3), "10 -> 11 torn, 11 -> 12 began odd, 12 -> 12 stable");

        // Never stable: odd for ever, then changing under every reading. `None`, after exactly the bound.
        hv.set_version(TIME_AT, 13);
        let mut calls = 0;
        assert_eq!(read_stable(&hv.0, TIME_AT, || calls += 1), None);
        assert_eq!(calls, VERSION_TRIES);
        hv.set_version(TIME_AT, 14);
        let mut calls = 0;
        assert_eq!(
            read_stable(&hv.0, TIME_AT, || {
                calls += 1;
                hv.set_version(TIME_AT, hv.version(TIME_AT) + 2);
            }),
            None
        );
        assert_eq!(calls, VERSION_TRIES);

        // Each structure has its own version: the wall clock's is stable while the system time's is odd.
        hv.set_version(TIME_AT, 15);
        hv.set_version(WALL_AT, 4);
        let mut calls = 0;
        assert_eq!(read_stable(&hv.0, WALL_AT, || calls += 1), Some(()));
        assert_eq!(calls, 1);
        // And the whole reading fails on the system time that never settles.
        hv.set_time(15, 0, 0, 0x8000_0000, 1);
        hv.set_wall(4, 1_798_000_000, 0);
        assert_eq!(read_pvclock(&hv.0), None, "a base from a structure the hypervisor was still writing");
    }

    /// `read_pvclock` on structures written by the test: the base is `wall + system time(tsc) - now(tsc)` for one TSC
    /// reading taken inside, with the structures at their offsets. Large, distinct values: a wrong sign, a swapped
    /// operand or a wrong offset is seconds off, the bracket is microseconds wide.
    #[test_case]
    fn wall_read_pvclock_computes_the_base_from_the_two_structures() {
        // The monotonic clock well above the bracket's width, so `+ now` instead of `- now` cannot pass.
        while now().as_nanos() < 200_000_000 {
            core::hint::spin_loop();
        }
        let hv = FakeHypervisor::take();
        const SYSTEM: u64 = 7_000_000_000_000;
        const WALL_SEC: u32 = 1_798_000_000;
        const WALL_NSEC: u32 = 123_456_789;
        let wall_ns = u64::from(WALL_SEC) * 1_000_000_000 + u64::from(WALL_NSEC);
        // mul 2^31 with shift 1: one tick is one nanosecond of system time.
        let tsc0 = crate::time::tsc::read();
        hv.set_time(2, tsc0, SYSTEM, 0x8000_0000, 1);
        hv.set_wall(6, WALL_SEC, WALL_NSEC);
        let got = read_pvclock(&hv.0).expect("two valid structures gave no base");
        let tsc1 = crate::time::tsc::read();
        // The TSC read inside was in tsc0..=tsc1.
        let low = wall_ns + SYSTEM - crate::time::at_tsc(tsc1).as_nanos();
        let high = wall_ns + SYSTEM + (tsc1 - tsc0) - crate::time::at_tsc(tsc0).as_nanos();
        assert!((low..=high).contains(&got), "the base {got} is outside {low}..={high}");
        info!("    a base from test-written structures: within a bracket of {} ns", high - low);
        // Half the rate (shift 0): the ticks since the timestamp count half, so with the timestamp `back` ticks back
        // the base is `back / 2` ns less than at the full rate (the scale is applied, and to the delta only).
        let tsc0 = crate::time::tsc::read();
        let back = (tsc0 / 2) & !1;
        assert!(back / 2 > 10_000_000, "the TSC counted only {tsc0} ticks: the two rates are too close to tell apart");
        hv.set_time(4, tsc0 - back, SYSTEM, 0x8000_0000, 0);
        let got = read_pvclock(&hv.0).expect("a valid structure at half the rate gave no base");
        let tsc1 = crate::time::tsc::read();
        let low = wall_ns + SYSTEM + back / 2 - crate::time::at_tsc(tsc1).as_nanos();
        let high = wall_ns + SYSTEM + (back + tsc1 - tsc0) / 2 - crate::time::at_tsc(tsc0).as_nanos();
        assert!((low..=high).contains(&got), "at half the rate the base {got} is outside {low}..={high}");

        // Every way the structures can be unusable is `None`, never a made-up base.
        let tsc = crate::time::tsc::read();
        hv.set_time(0, tsc, SYSTEM, 0x8000_0000, 1);
        assert_eq!(read_pvclock(&hv.0), None, "system-time version 0: the hypervisor never wrote it");
        hv.set_time(2, tsc, SYSTEM, 0, 1);
        assert_eq!(read_pvclock(&hv.0), None, "a multiplier of 0");
        hv.set_time(2, tsc, SYSTEM, 0x8000_0000, 1);
        hv.set_wall(0, WALL_SEC, WALL_NSEC);
        assert_eq!(read_pvclock(&hv.0), None, "wall-clock version 0: the hypervisor never wrote it");
        hv.set_wall(7, WALL_SEC, WALL_NSEC);
        assert_eq!(read_pvclock(&hv.0), None, "a wall clock that stays odd");
        hv.set_wall(6, WALL_SEC, WALL_NSEC);
        assert!(read_pvclock(&hv.0).is_some(), "the structures are valid again");
        hv.set_time(2, u64::MAX, SYSTEM, 0x8000_0000, 1);
        assert_eq!(read_pvclock(&hv.0), None, "a timestamp ahead of the TSC");
        hv.set_time(2, tsc, u64::MAX, 0x8000_0000, 1);
        assert_eq!(read_pvclock(&hv.0), None, "a system time that overflows");
        hv.set_time(2, tsc, SYSTEM, 0x8000_0000, 32);
        assert_eq!(read_pvclock(&hv.0), None, "a shift out of range");
        // A wall clock of 0 with no system time: the base would be before 1970.
        hv.set_time(2, tsc, 0, 0x8000_0000, 1);
        hv.set_wall(6, 0, 0);
        assert_eq!(read_pvclock(&hv.0), None, "a base before the epoch");
        // An all-zero buffer (the state before the hypervisor answers).
        hv.write(0, &[0; PV_BUFFER_SIZE]);
        assert_eq!(read_pvclock(&hv.0), None);
        // None of it touched the clock in use.
        assert!(rule::plausible(BASE.ns.load(Ordering::Relaxed)));
    }

    /// While one user has the buffer, another gets no reading (and writes no MSR: this also runs where there is no
    /// KVM clock); afterwards the real source reads as before.
    #[test_case]
    fn wall_kvm_reading_is_refused_while_the_buffer_is_in_use() {
        {
            let hv = FakeHypervisor::take();
            hv.set_time(2, 0, 0, 0x8000_0000, 1);
            hv.set_wall(2, 1_798_000_000, 0);
            assert_eq!(kvm_base(), None, "a second user got the buffer");
            // The refused call left the holder's bytes and its claim alone.
            assert_eq!((hv.version(TIME_AT), hv.version(WALL_AT)), (2, 2));
            assert!(PV_BUSY.load(Ordering::Relaxed));
        }
        assert!(!PV_BUSY.load(Ordering::Relaxed));
        {
            let buffer = PvGuard::take().expect("the pvclock buffer is still in use");
            assert_eq!(buffer.bytes::<PV_BUFFER_SIZE>(0), [0; PV_BUFFER_SIZE]);
        }
        if kvm_offered() {
            let base = kvm_base().expect("KVM's wall clock no longer reads after a test used the buffer");
            assert!(base.abs_diff(BASE.ns.load(Ordering::Relaxed)) < 1_000_000_000);
        } else {
            // Not offered: no reading with the buffer free either (and no WRMSR: it would fault on a hypervisor that
            // is not KVM).
            assert_eq!(kvm_base(), None, "a KVM reading where CPUID offers none");
            assert!(!PV_BUSY.load(Ordering::Relaxed));
            info!("    no KVM wall clock here (not KVM): only the refusals were checked");
        }
    }

    /// `init`'s decision on readings it did not take: without a usable source the boot fails with its message, an
    /// implausible KVM value falls back to the RTC, and deciding touches neither the clock in use nor a source.
    #[test_case]
    fn wall_init_decides_between_the_readings_and_fails_without_a_usable_one() {
        let (base, from, held) = (BASE.ns.load(Ordering::Relaxed), source(), versions());
        const MESSAGE: &str = "no usable wall clock: neither KVM's nor the CMOS RTC gave a time";
        let plausible = rule::PLAUSIBLE_FROM_NS + 7 * 365 * 86_400 * 1_000_000_000;
        let too_early = rule::PLAUSIBLE_FROM_NS - 1;
        let too_late = rule::PLAUSIBLE_UNTIL_NS;
        assert!(rule::plausible(plausible) && !rule::plausible(too_early) && !rule::plausible(too_late));

        // No source at all, and sources that read but hold no believable time (0: a structure never written, an RTC
        // that lost its battery).
        for (kvm, rtc) in [
            (None, None),
            (Some(0), None),
            (None, Some(0)),
            (Some(too_early), Some(too_late)),
            (Some(too_late), Some(too_early)),
            (Some(u64::MAX), Some(u64::MAX)),
        ] {
            assert_eq!(decide(kvm, rtc), Err(MESSAGE), "KVM {kvm:?}, RTC {rtc:?}");
        }
        // KVM offered but implausible (or its read failed): the RTC, with no disagreement to report.
        let rtc_choice = rule::Choice { base_ns: plausible, source: Source::Rtc, disagree: false };
        for kvm in [None, Some(0), Some(too_early), Some(too_late), Some(u64::MAX)] {
            assert_eq!(decide(kvm, Some(plausible)), Ok(rtc_choice), "KVM {kvm:?}");
        }
        // KVM plausible: KVM, whatever the RTC says; a plausible RTC far away is reported, and KVM's kept.
        let kvm_choice = rule::Choice { base_ns: plausible, source: Source::Kvm, disagree: false };
        for rtc in [None, Some(0), Some(too_late), Some(plausible - 2_000_000_000), Some(plausible)] {
            assert_eq!(decide(Some(plausible), rtc), Ok(kvm_choice), "RTC {rtc:?}");
        }
        let local_time = plausible + 3 * 3600 * 1_000_000_000;
        assert_eq!(decide(Some(plausible), Some(local_time)), Ok(rule::Choice { disagree: true, ..kvm_choice }));

        // Deciding installed nothing and read nothing.
        assert_eq!((BASE.ns.load(Ordering::Relaxed), source(), versions()), (base, from, held));
    }

    /// The century register the FADT names reads 20 in BCD (QEMU, this century), and the time decodes to the same
    /// year with and without it.
    #[test_case]
    fn wall_rtc_century_register_agrees_with_the_default() {
        let info = acpi::cmos_rtc();
        assert!(info.present, "QEMU's FADT says there is no CMOS RTC");
        let index = info.century_index.expect("QEMU's FADT names a century register");
        let mut stable = None;
        for _ in 0..10_000 {
            // SAFETY: the FADT says the RTC is present (asserted above); interrupts are off, and the tests run on the
            // boot CPU, the only core that reads the RTC.
            let attempt = without_interrupts(|| rtc::attempt(Some(index), |i| unsafe { cmos_read(i) }));
            if let rtc::Attempt::Stable(raw) = attempt {
                stable = Some(raw);
                break;
            }
        }
        let raw = stable.expect("no stable RTC read in 10000 tries");
        assert_eq!(raw.status_b & rtc::STATUS_B_BINARY, 0, "QEMU's RTC is in BCD mode");
        assert_eq!(raw.century, Some(0x20));
        let with = rtc::decode(raw).expect("the RTC's registers hold no time");
        assert_eq!(rtc::decode(rtc::RtcRaw { century: None, ..raw }), Some(with));
        let date = DateTime::from_unix_secs(with);
        assert!((2026..2100).contains(&date.year), "the RTC shows the year {}", date.year);
    }

    /// The RTC on its own: a time that decodes, a base that stays put between reads (within the RTC's resolution),
    /// and a read that is quick.
    #[test_case]
    fn wall_rtc_reads_a_stable_plausible_time() {
        let info = acpi::cmos_rtc();
        assert!(info.present, "QEMU's FADT says there is no CMOS RTC");
        // QEMU names its century register (index 0x32).
        assert_eq!(info.century_index, Some(0x32));
        let start = now();
        let first = rtc_base().expect("the RTC read failed");
        let took = now() - start;
        let second = rtc_base().expect("the second RTC read failed");
        let moved = diff_us(second, first);
        info!("    RTC base {} ms, read in {took:?}; a second read differs by {moved} us", first / 1_000_000);
        assert!(rule::plausible(first), "the RTC's base {first} ns is outside 2020..2200");
        // Each base is late by the part of the second not shown: two differ by less than a second, plus the reads.
        assert!(second.abs_diff(first) < 1_500_000_000, "two RTC reads differ by {} us", diff_us(second, first));
        assert!(took < Duration::from_nanos(rtc::TIMEOUT_NS) * 5, "the RTC read took {took:?}");
        // And it is the clock in use, or within its lateness (under 2 s under QEMU) of KVM's.
        let base = BASE.ns.load(Ordering::Relaxed);
        assert!(first.abs_diff(base) < 3_000_000_000, "the RTC is {} us from the clock in use", diff_us(first, base));
    }
}
