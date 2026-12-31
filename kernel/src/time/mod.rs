//! The clock (roadmap 1.1): the TSC frequency, a monotonic `now()`, `busy_wait`, and the LAPIC timer frequency. The
//! wall clock (Unix time, for key expiry) is [`wall`].
//!
//! The TSC frequency comes from the first source that works, in this order:
//! 1. the hypervisor timing leaf 0x40000010 (EAX = TSC kHz), if CPUID.1:ECX[31] is set and leaf 0x40000000 reports it
//!    (QEMU/KVM only exposes it with `+invtsc`, which xtask passes; without it max leaf is 0x40000001);
//! 2. CPUID 0x15 (`ECX · EBX / EAX`, Intel only), if all three are nonzero;
//! 3. calibration against the ACPI PM timer: the median of 5 windows of 50 ms.
//!
//! HPET is not used (follow-up in the roadmap); without a PM timer and without a leaf, `init` fails.
//!
//! The conversions are precomputed `timeconv::Scale`s, stored in relaxed atomics that `init` writes once before any
//! other core runs; afterwards they are only read, so the hot path (`now`) is an LFENCE, an RDTSC, three plain loads, a
//! 64×64→128 multiply and a shift.

pub mod pm_timer;
pub mod tsc;
pub mod wall;

use core::{
    fmt,
    sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
};

use raw_cpuid::{CpuId, native_cpuid::cpuid_count};
use spin::Once;
use timeconv::{NANOS_PER_SEC, Scale, duration_as_nanos_saturating};

pub use core::time::Duration;
pub use timeconv::Instant;

use crate::cpu::{lapic::TIMER_DIVIDE, per_cpu::with_local_apic};

/// A TSC or LAPIC timer frequency outside this range is treated as wrong.
pub const PLAUSIBLE_TSC_HZ: core::ops::RangeInclusive<u64> = 100_000_000..=10_000_000_000;
pub const PLAUSIBLE_LAPIC_TIMER_HZ: core::ops::RangeInclusive<u64> = 1_000_000..=10_000_000_000;

/// PM-timer calibration of the TSC: median of this many windows of this length. 50 ms × 5 keeps boot cost at 250 ms
/// while a VM exit on each PM timer read (tens of µs nested) stays below 0.1% of a window.
const TSC_CALIBRATION_WINDOWS: usize = 5;
const TSC_CALIBRATION_WINDOW: Duration = Duration::from_millis(50);
/// LAPIC timer calibration against the TSC: median of 3 windows of 10 ms.
const LAPIC_CALIBRATION_WINDOWS: usize = 3;
const LAPIC_CALIBRATION_WINDOW: Duration = Duration::from_millis(10);
/// A hypervisor-reported LAPIC frequency is used only if it is this close to the measured one.
const LAPIC_LEAF_AGREEMENT_PPM: u64 = 20_000;

/// Where the TSC frequency came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TscSource {
    HypervisorLeaf,
    Cpuid15,
    PmTimer,
}

impl fmt::Display for TscSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TscSource::HypervisorLeaf => "hypervisor leaf 0x40000010",
            TscSource::Cpuid15 => "CPUID 0x15",
            TscSource::PmTimer => "ACPI PM timer calibration",
        })
    }
}

/// Written by `init`/`init_lapic_timer` on the boot CPU before any other core starts, then only read. Relaxed atomics
/// compile to plain loads and stores on x86; `align(64)` keeps these read-mostly values on their own cache line.
#[repr(C, align(64))]
struct Params {
    tsc_at_init: AtomicU64,
    tsc_to_ns_mult: AtomicU64,
    tsc_to_ns_shift: AtomicU32,
    ns_to_tsc_shift: AtomicU32,
    ns_to_tsc_mult: AtomicU64,
    /// Nanoseconds → LAPIC timer counts at divide 16. 0 until `init_lapic_timer`.
    ns_to_lapic_mult: AtomicU64,
    ns_to_lapic_shift: AtomicU32,
    tsc_hz: AtomicU64,
    lapic_timer_hz: AtomicU64,
}

static PARAMS: Params = Params {
    tsc_at_init: AtomicU64::new(0),
    tsc_to_ns_mult: AtomicU64::new(0),
    tsc_to_ns_shift: AtomicU32::new(0),
    ns_to_tsc_shift: AtomicU32::new(0),
    ns_to_tsc_mult: AtomicU64::new(0),
    ns_to_lapic_mult: AtomicU64::new(0),
    ns_to_lapic_shift: AtomicU32::new(0),
    tsc_hz: AtomicU64::new(0),
    lapic_timer_hz: AtomicU64::new(0),
};

/// Hypervisors whose leaf 0x40000010 (VMware's timing-leaf convention) is trusted: the same set Linux trusts
/// (`arch/x86/kernel/cpu/vmware.c` for VMware, KVM and QEMU/TCG via `vmware-cpuid-freq`). Another hypervisor may use
/// the 0x400000xx range for something else, so its leaf 0x40000010 is ignored.
const TRUSTED_TIMING_LEAF_SIGNATURES: [&[u8; 12]; 3] = [b"KVMKVMKVM\0\0\0", b"VMwareVMware", b"TCGTCGTCGTCG"];

/// What CPUID says about clocks, read once in `init` (cold; for the boot log and the LAPIC cross-check).
#[derive(Clone, Copy, Debug)]
pub struct ClockFeatures {
    pub vendor: [u8; 12],
    /// Leaf 0x40000000 EBX/ECX/EDX and EAX (highest hypervisor leaf), if CPUID.1:ECX[31] is set.
    pub hypervisor: Option<([u8; 12], u32)>,
    /// Leaf 0x40000010: (TSC kHz, LAPIC bus kHz), if the hypervisor reports it with a nonzero TSC and is one whose
    /// leaf we trust (`TRUSTED_TIMING_LEAF_SIGNATURES`).
    pub hypervisor_timing: Option<(u32, u32)>,
    /// The hypervisor reports leaf 0x40000010 but its signature is not trusted, so the leaf was ignored.
    pub hypervisor_timing_untrusted: bool,
    /// CPUID 0x15 TSC Hz, if all three fields are nonzero.
    pub cpuid15_tsc_hz: Option<u64>,
    /// CPUID 0x16 base MHz, if nonzero (sanity check only: it is the marketing base, not the TSC).
    pub cpuid16_base_mhz: Option<u16>,
    pub invariant_tsc: bool,
    pub tsc_deadline: bool,
    pub x2apic: bool,
}

impl ClockFeatures {
    pub fn detect() -> ClockFeatures {
        let cpuid = CpuId::new();
        let mut vendor = [0; 12];
        let leaf0 = cpuid_count(0, 0);
        vendor[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
        vendor[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
        vendor[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

        let features = cpuid.get_feature_info();
        let has_hypervisor = features.as_ref().is_some_and(|f| f.has_hypervisor());
        let hypervisor = has_hypervisor.then(|| {
            let leaf = cpuid_count(0x4000_0000, 0);
            let mut signature = [0; 12];
            signature[0..4].copy_from_slice(&leaf.ebx.to_le_bytes());
            signature[4..8].copy_from_slice(&leaf.ecx.to_le_bytes());
            signature[8..12].copy_from_slice(&leaf.edx.to_le_bytes());
            (signature, leaf.eax)
        });
        let reported_timing = hypervisor
            .filter(|&(_, max_leaf)| max_leaf >= 0x4000_0010)
            .map(|_| cpuid_count(0x4000_0010, 0))
            .filter(|leaf| leaf.eax != 0)
            .map(|leaf| (leaf.eax, leaf.ebx));
        let trusted = hypervisor.is_some_and(|(sig, _)| TRUSTED_TIMING_LEAF_SIGNATURES.contains(&&sig));
        let hypervisor_timing = reported_timing.filter(|_| trusted);
        let hypervisor_timing_untrusted = reported_timing.is_some() && !trusted;

        ClockFeatures {
            vendor,
            hypervisor,
            hypervisor_timing,
            hypervisor_timing_untrusted,
            cpuid15_tsc_hz: cpuid
                .get_tsc_info()
                .and_then(|t| timeconv::cpuid15_tsc_hz(t.denominator(), t.numerator(), t.nominal_frequency())),
            cpuid16_base_mhz: cpuid
                .get_processor_frequency_info()
                .map(|f| f.processor_base_frequency())
                .filter(|&mhz| mhz != 0),
            invariant_tsc: cpuid.get_advanced_power_mgmt_info().is_some_and(|a| a.has_invariant_tsc()),
            tsc_deadline: features.as_ref().is_some_and(|f| f.has_tsc_deadline()),
            x2apic: features.as_ref().is_some_and(|f| f.has_x2apic()),
        }
    }
}

static FEATURES: Once<ClockFeatures> = Once::new();
static TSC_SOURCE: Once<TscSource> = Once::new();

/// Finds the TSC frequency, sets up `now()` and `busy_wait`, and logs the clock diagnostics. Call once on the boot
/// CPU, after `acpi::init` (for the PM timer) and before any other core starts.
pub fn init() -> Result<(), &'static str> {
    let features = *FEATURES.call_once(ClockFeatures::detect);

    let from_leaf = features
        .hypervisor_timing
        .map(|(tsc_khz, _)| (u64::from(tsc_khz) * 1_000, TscSource::HypervisorLeaf))
        .filter(|(hz, _)| PLAUSIBLE_TSC_HZ.contains(hz))
        .or_else(|| {
            features.cpuid15_tsc_hz.map(|hz| (hz, TscSource::Cpuid15)).filter(|(hz, _)| PLAUSIBLE_TSC_HZ.contains(hz))
        });
    let (tsc_hz, source) = match from_leaf {
        Some(found) => found,
        None => {
            let pm = pm_timer::get()?;
            let hz = calibrate_tsc_hz(pm).ok_or("the PM timer does not advance")?;
            if !PLAUSIBLE_TSC_HZ.contains(&hz) {
                return Err("PM-timer calibration gave an implausible TSC frequency");
            }
            (hz, TscSource::PmTimer)
        }
    };

    let to_ns = Scale::new(tsc_hz, NANOS_PER_SEC).ok_or("TSC frequency is zero")?;
    let to_tsc = Scale::new(NANOS_PER_SEC, tsc_hz).ok_or("TSC frequency is zero")?;
    PARAMS.tsc_to_ns_mult.store(to_ns.mult(), Relaxed);
    PARAMS.tsc_to_ns_shift.store(to_ns.shift(), Relaxed);
    PARAMS.ns_to_tsc_mult.store(to_tsc.mult(), Relaxed);
    PARAMS.ns_to_tsc_shift.store(to_tsc.shift(), Relaxed);
    PARAMS.tsc_hz.store(tsc_hz, Relaxed);
    PARAMS.tsc_at_init.store(tsc::read(), Relaxed);
    TSC_SOURCE.call_once(|| source);

    log_diagnostics(&features, tsc_hz, source);
    if !features.invariant_tsc {
        warn!("time: the TSC is not invariant (CPUID 0x80000007 EDX[8]); now() may drift if the CPU changes P-states");
    }
    Ok(())
}

fn log_diagnostics(f: &ClockFeatures, tsc_hz: u64, source: TscSource) {
    struct Signature<'a>(&'a [u8; 12]);
    impl fmt::Display for Signature<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            for &b in self.0.iter().filter(|&&b| b != 0) {
                let c = if b.is_ascii_graphic() || b == b' ' { b as char } else { '?' };
                fmt::Write::write_char(f, c)?;
            }
            Ok(())
        }
    }
    struct YesNo(bool);
    impl fmt::Display for YesNo {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(if self.0 { "yes" } else { "no" })
        }
    }
    /// `value unit`, or `no`.
    struct Opt<T>(Option<T>, &'static str);
    impl<T: fmt::Display> fmt::Display for Opt<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match &self.0 {
                Some(v) => write!(f, "{v} {}", self.1),
                None => f.write_str("no"),
            }
        }
    }
    struct Hypervisor<'a>(Option<&'a ([u8; 12], u32)>);
    impl fmt::Display for Hypervisor<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.0 {
                Some((sig, max)) => write!(f, "\"{}\" (max leaf {max:#x})", Signature(sig)),
                None => f.write_str("none"),
            }
        }
    }
    struct Timing(Option<(u32, u32)>, bool);
    impl fmt::Display for Timing {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.0 {
                Some((tsc, lapic)) => write!(f, "TSC {tsc} kHz / LAPIC {lapic} kHz"),
                None if self.1 => f.write_str("ignored (hypervisor signature not trusted)"),
                None => f.write_str("no"),
            }
        }
    }
    info!(
        "time: vendor {}, hypervisor {}, leaf 0x15 {}, leaf 0x16 base {}, leaf 0x40000010 {}, invariant TSC {}, \
         TSC-deadline {}, x2APIC {}; TSC {} Hz from {}",
        Signature(&f.vendor),
        Hypervisor(f.hypervisor.as_ref()),
        Opt(f.cpuid15_tsc_hz, "Hz"),
        Opt(f.cpuid16_base_mhz, "MHz"),
        Timing(f.hypervisor_timing, f.hypervisor_timing_untrusted),
        YesNo(f.invariant_tsc),
        YesNo(f.tsc_deadline),
        YesNo(f.x2apic),
        tsc_hz,
        source
    );
}

/// The TSC frequency measured against the PM timer: median of `TSC_CALIBRATION_WINDOWS` windows.
pub fn calibrate_tsc_hz(pm: pm_timer::PmTimer) -> Option<u64> {
    let mut samples = [0; TSC_CALIBRATION_WINDOWS];
    for sample in &mut samples {
        *sample = pm.measure_tsc_hz(duration_as_nanos_saturating(TSC_CALIBRATION_WINDOW))?;
    }
    timeconv::median(&mut samples)
}

/// The LAPIC timer input frequency measured against the TSC on this core: median of `LAPIC_CALIBRATION_WINDOWS`.
pub fn calibrate_lapic_timer_hz() -> Option<u64> {
    let tsc_hz = tsc_hz();
    let mut samples = [0; LAPIC_CALIBRATION_WINDOWS];
    for sample in &mut samples {
        // SAFETY: `per_cpu_init` ran on this core (callers: `init_lapic_timer` and tests), and the closure does not
        // re-enter `with_local_apic`.
        *sample = unsafe { with_local_apic(|lapic| lapic.measure_timer_hz(LAPIC_CALIBRATION_WINDOW, tsc_hz)) }?;
    }
    timeconv::median(&mut samples)
}

/// Measures the LAPIC timer frequency on the boot CPU and stores it for every core (the timer runs from the bus or
/// core crystal clock, which is platform-wide: SDM Vol. 3A, "APIC Timer"). Uses the hypervisor's leaf 0x40000010 value
/// instead when it agrees within 2%. Call once, after `init` and `per_cpu_init`.
pub fn init_lapic_timer() -> Result<(), &'static str> {
    if tsc_hz() == 0 {
        return Err("time::init has not run");
    }
    let measured = calibrate_lapic_timer_hz().ok_or("the LAPIC timer does not count")?;
    let leaf =
        FEATURES.get().and_then(|f| f.hypervisor_timing).map(|(_, khz)| u64::from(khz) * 1_000).filter(|&hz| hz != 0);
    let (hz, from_leaf) = match leaf {
        Some(leaf_hz) if timeconv::relative_diff_ppm(leaf_hz, measured) <= LAPIC_LEAF_AGREEMENT_PPM => (leaf_hz, true),
        Some(leaf_hz) => {
            warn!(
                "time: hypervisor reports a {leaf_hz} Hz LAPIC timer but it measures {measured} Hz; using the measurement"
            );
            (measured, false)
        }
        None => (measured, false),
    };
    if !PLAUSIBLE_LAPIC_TIMER_HZ.contains(&hz) {
        return Err("implausible LAPIC timer frequency");
    }
    let scale = Scale::new(NANOS_PER_SEC, hz / TIMER_DIVIDE).ok_or("LAPIC timer frequency below the divider")?;
    PARAMS.ns_to_lapic_mult.store(scale.mult(), Relaxed);
    PARAMS.ns_to_lapic_shift.store(scale.shift(), Relaxed);
    PARAMS.lapic_timer_hz.store(hz, Relaxed);
    // SAFETY: `per_cpu_init` ran on this core; the closure does not re-enter.
    let deadline = unsafe { with_local_apic(|lapic| lapic.uses_tsc_deadline()) };
    struct Source(bool, u64);
    impl fmt::Display for Source {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            if self.0 {
                write!(f, "hypervisor leaf 0x40000010; measured {} Hz", self.1)
            } else {
                f.write_str("measured against the TSC")
            }
        }
    }
    info!(
        "time: LAPIC timer {hz} Hz ({}), one-shot via {}",
        Source(from_leaf, measured),
        if deadline { "TSC-deadline" } else { "count / 16" }
    );
    Ok(())
}

/// Nanoseconds since `time::init` (early boot). Monotonic on a core. Across cores it is comparable only as far as the
/// TSCs agree: `smp::tsc_sync` measures that at boot (0 under KVM) and warns if it is above its tolerance, in which
/// case compare `now()` values only from the same core. Hot path: no division, no lock, no branch beyond
/// a saturation check. Before `init` it returns `Instant::ZERO`.
#[inline]
pub fn now() -> Instant {
    at_tsc(tsc::read())
}

/// What [`now`] returns at the TSC value `tsc` (a reading of [`tsc::read`] on this machine): for a caller that needs
/// the same reading for another clock too (`wall`: KVM's system time and this clock at one TSC value).
#[inline(always)]
pub(crate) fn at_tsc(tsc: u64) -> Instant {
    let ticks = tsc.saturating_sub(PARAMS.tsc_at_init.load(Relaxed));
    let scale = Scale::from_parts(PARAMS.tsc_to_ns_mult.load(Relaxed), PARAMS.tsc_to_ns_shift.load(Relaxed));
    Instant::from_nanos(scale.apply(ticks))
}

/// TSC ticks in `d` (rounded down). 0 before `init`.
#[inline]
pub fn nanos_to_tsc(d: Duration) -> u64 {
    let scale = Scale::from_parts(PARAMS.ns_to_tsc_mult.load(Relaxed), PARAMS.ns_to_tsc_shift.load(Relaxed));
    scale.apply(duration_as_nanos_saturating(d))
}

/// LAPIC timer counts (at divide 16) in `d`, rounded down.
///
/// # Panics
///
/// If `init_lapic_timer` has not run.
#[inline]
pub fn nanos_to_lapic_counts(d: Duration) -> u64 {
    let mult = PARAMS.ns_to_lapic_mult.load(Relaxed);
    assert!(mult != 0, "time::init_lapic_timer has not run");
    Scale::from_parts(mult, PARAMS.ns_to_lapic_shift.load(Relaxed)).apply(duration_as_nanos_saturating(d))
}

/// Spins for at least `d` as measured by the TSC at the frequency `init` found (so up to that frequency's error;
/// interrupts that arrive meanwhile only make it longer). `nanos_to_tsc` rounds down, so it waits for one tick more
/// than that.
///
/// # Panics
///
/// In debug builds, before `init` (it would return at once).
pub fn busy_wait(d: Duration) {
    debug_assert!(tsc_hz() != 0, "busy_wait before time::init");
    let ticks = nanos_to_tsc(d);
    let start = tsc::read();
    while tsc::read().wrapping_sub(start) <= ticks {
        core::hint::spin_loop();
    }
}

/// TSC frequency in Hz; 0 before `init`.
pub fn tsc_hz() -> u64 {
    PARAMS.tsc_hz.load(Relaxed)
}

/// LAPIC timer input frequency (before the divider) in Hz; 0 before `init_lapic_timer`.
pub fn lapic_timer_hz() -> u64 {
    PARAMS.lapic_timer_hz.load(Relaxed)
}

pub fn tsc_source() -> Option<TscSource> {
    TSC_SOURCE.get().copied()
}

pub fn features() -> Option<&'static ClockFeatures> {
    FEATURES.get()
}

#[cfg(test)]
mod tests;
