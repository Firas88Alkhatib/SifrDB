//! The local APIC: setup, per-core register access, EOI, self-IPIs and the one-shot timer.
//!
//! Every core decides once, in `per_cpu_init`, whether its LAPIC is in x2APIC mode (registers are MSRs) or xAPIC mode
//! (registers are MMIO at the MADT base) and stores that as a [`LapicRegs`] in its `PerCPU`. EOI then reads it with one
//! GS-relative load and does a single WRMSR or MMIO write. State that changes (the `x2apic` crate's `LocalApic`, the
//! cached LVT Timer value) lives in [`LapicState`], reached only through `per_cpu::with_local_apic`.

use core::{arch::asm, mem::offset_of, time::Duration};

use acpi_crate::sdt::madt::{Madt, MadtEntry};
use raw_cpuid::CpuId;
use spin::Once;
use x2apic::lapic::{LocalApic, LocalApicBuilder, TimerDivide, TimerMode};
use x86_64::{PhysAddr, VirtAddr, instructions::interrupts::without_interrupts, registers::model_specific::Msr};

use crate::{
    acpi::get_acpi,
    cpu::{
        idt::{APIC_ERROR_VECTOR, SPURIOUS_VECTOR, TIMER_VECTOR},
        per_cpu::PerCPU,
    },
    memory, time,
};

/// A LAPIC register: its x2APIC MSR and its xAPIC MMIO offset. Intel SDM Vol. 3A, "Local APIC Register Address Map"
/// (Table 11-1, xAPIC) and "Local APIC Register Address Map Supported by x2APIC" (Table 11-6); the same values are in
/// the `x2apic` crate (`lapic_msr.rs`).
#[derive(Clone, Copy)]
struct Reg {
    msr: u32,
    mmio: u64,
}

const EOI: Reg = Reg { msr: 0x80B, mmio: 0x0B0 };
/// In-service register, bits 0..32; ISR word `n` is at `msr + n` / `mmio + 0x10·n`.
const ISR0: Reg = Reg { msr: 0x810, mmio: 0x100 };
const ESR: Reg = Reg { msr: 0x828, mmio: 0x280 };
/// Interrupt command register. xAPIC: low dword at 0x300, high dword (destination in bits 31:24) at 0x310. x2APIC:
/// one 64-bit MSR 0x830 (destination in bits 63:32). Only `write_icr` writes it.
const ICR_LOW: Reg = Reg { msr: 0x830, mmio: 0x300 };
const XAPIC_ICR_HIGH_OFFSET: u64 = 0x310;
const LVT_TIMER: Reg = Reg { msr: 0x832, mmio: 0x320 };
const TIMER_INITIAL_COUNT: Reg = Reg { msr: 0x838, mmio: 0x380 };
/// x2APIC only: writing a vector sends a fixed self-IPI (SDM Vol. 3A, "SELF IPI Register"). The `x2apic` crate also
/// uses this in xAPIC mode (as MMIO offset 0xFFFF, past the register page), so `send_self_ipi` doesn't use the crate.
const X2APIC_SELF_IPI_MSR: u32 = 0x83F;
/// IA32_APIC_BASE: bit 10 is "x2APIC enable" (EXTD).
const IA32_APIC_BASE_MSR: u32 = 0x1B;
const APIC_BASE_X2APIC_ENABLE: u64 = 1 << 10;
/// Absolute TSC value at which a TSC-deadline timer fires; 0 disarms (SDM Vol. 3A, "TSC-Deadline Mode").
const IA32_TSC_DEADLINE_MSR: u32 = 0x6E0;

/// LVT Timer fields (SDM Vol. 3A, "Local Vector Table"): vector in bits 0..8, mask bit 16, mode in bits 17..19.
const LVT_MASKED: u32 = 1 << 16;
const LVT_MODE_ONE_SHOT: u32 = 0b00 << 17;
const LVT_MODE_TSC_DEADLINE: u32 = 0b10 << 17;
/// ICR fields: delivery mode fixed (000, bits 8..11), level assert (bit 14), destination shorthand "self" (01, bits
/// 18..20), delivery status (bit 12, xAPIC only: set while the IPI is not yet accepted).
const ICR_LEVEL_ASSERT: u32 = 1 << 14;
const ICR_SHORTHAND_SELF: u32 = 0b01 << 18;
const ICR_DELIVERY_PENDING: u32 = 1 << 12;

/// The LAPIC timer runs at its input clock divided by this (`TimerDivide::Div16`), in calibration and count mode.
pub const TIMER_DIVIDE: u64 = 16;

/// The longest delay [`LapicState::arm_oneshot`] arms the timer for: a longer one fires after this much, early.
/// Whoever arms it for a deadline arms again while the deadline is ahead (the reactor does at every sleep: its
/// `Armed` holds the timer-interrupt count, and a `Sleep` never completes early), so a deadline centuries away (one
/// derived from stored data: a key's expiry) costs a wake every ten minutes instead of a deadline that does not fit.
pub const MAX_ONESHOT: Duration = Duration::from_secs(600);

/// How this core reaches its LAPIC registers, decided once per core in `per_cpu_init`: 0 means x2APIC mode (MSRs),
/// anything else is the virtual address of the xAPIC register page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct LapicRegs(u64);

impl LapicRegs {
    /// Reads IA32_APIC_BASE to see which mode the (already enabled) LAPIC is in, so the choice matches the hardware
    /// state rather than a separate guess.
    fn current() -> LapicRegs {
        // SAFETY: IA32_APIC_BASE (0x1B) exists on every CPU with a LAPIC (`new_lapic` just enabled it); reading it has
        // no side effect.
        let base = unsafe { Msr::new(IA32_APIC_BASE_MSR).read() };
        if base & APIC_BASE_X2APIC_ENABLE != 0 {
            LapicRegs(0)
        } else {
            // `new_lapic` mapped the page before enabling the LAPIC, so this only reads the cached address.
            LapicRegs(get_lapic_virt().expect("xAPIC register page not mapped").as_u64())
        }
    }

    pub fn is_x2apic(self) -> bool {
        self.0 == 0
    }

    /// # Safety
    ///
    /// `self` describes the calling core's LAPIC (it came from this core's `PerCPU`), and `reg` is readable.
    #[inline(always)]
    unsafe fn read(self, reg: Reg) -> u32 {
        if self.is_x2apic() {
            // SAFETY: the caller guarantees x2APIC mode, where `reg.msr` is a readable LAPIC MSR; LAPIC registers are
            // 32 bits wide (except the ICR, not read here), so the truncation is lossless.
            unsafe { Msr::new(reg.msr).read() as u32 }
        } else {
            // SAFETY: the caller guarantees xAPIC mode with the register page mapped uncached at `self.0`
            // (`vmm::map_mmio`); `reg.mmio` is a 16-byte aligned register.
            unsafe { ((self.0 + reg.mmio) as *const u32).read_volatile() }
        }
    }

    /// # Safety
    ///
    /// As for `read`, and writing `value` to `reg` must not break an invariant the caller relies on.
    #[inline(always)]
    unsafe fn write(self, reg: Reg, value: u32) {
        if self.is_x2apic() {
            // SAFETY: see `read`; the caller vouches for the effect of the write.
            unsafe { Msr::new(reg.msr).write(value as u64) }
        } else {
            // SAFETY: see `read`; the caller vouches for the effect of the write.
            unsafe { ((self.0 + reg.mmio) as *mut u32).write_volatile(value) }
        }
    }
}

static LAPIC_VIRT_ADDR: Once<VirtAddr> = Once::new();

/// Bytes of the xAPIC register page.
const XAPIC_PAGE_SIZE: u64 = 4096;

/// The LAPIC's physical base from the MADT (the 64-bit override entry wins over the 32-bit header field).
fn lapic_phys() -> Result<PhysAddr, &'static str> {
    let binding = get_acpi().find_table::<Madt>().ok_or("Cannot read MADT table")?;
    let madt = binding.get();
    let lapic_phys_addr = madt
        .entries()
        .find_map(|e| match e {
            MadtEntry::LocalApicAddressOverride(o) => Some(o.local_apic_address),
            _ => None,
        })
        .unwrap_or(madt.local_apic_address as u64);
    PhysAddr::try_new(lapic_phys_addr).map_err(|_| "MADT LAPIC address is not a physical address")
}

/// The virtual address of the xAPIC register page, mapped uncached by `vmm::map_mmio` (not through the WB
/// physical-memory window) on the first call. Every core's LAPIC sits at the same physical address, so one mapping
/// serves all.
fn get_lapic_virt() -> Result<VirtAddr, &'static str> {
    LAPIC_VIRT_ADDR.try_call_once(|| memory::vmm::map_mmio(lapic_phys()?, XAPIC_PAGE_SIZE)).copied()
}

/// Enables this core's LAPIC (x2APIC mode when CPUID reports it, which is how the `x2apic` crate decides) with the
/// timer masked and stopped, and returns its per-core state. Call once per core, with interrupts disabled.
pub fn new_lapic() -> Result<LapicState, &'static str> {
    let mut lapic = LocalApicBuilder::new()
        .timer_vector(TIMER_VECTOR as usize)
        .error_vector(APIC_ERROR_VECTOR as usize)
        .spurious_vector(SPURIOUS_VECTOR as usize)
        .set_xapic_base(get_lapic_virt()?.as_u64())
        // One-shot with a zero count: the timer is stopped until `LapicState::arm_oneshot`.
        .timer_initial(0)
        .timer_divide(TimerDivide::Div16)
        .timer_mode(TimerMode::OneShot)
        .build()?;

    // SAFETY: the builder configured this core's LAPIC at its MADT base (mapped uncached by `get_lapic_virt`);
    // enabling it with interrupts off means no LAPIC interrupt arrives before the timer is masked again.
    without_interrupts(|| unsafe {
        // `enable` also unmasks the timer; mask it until something arms it.
        lapic.enable();
        lapic.disable_timer();
    });

    let tsc_deadline = CpuId::new().get_feature_info().is_some_and(|f| f.has_tsc_deadline());
    Ok(LapicState {
        lapic,
        regs: LapicRegs::current(),
        lvt_timer: None,
        tsc_deadline,
        timer_epoch: 0,
        max_oneshot: MAX_ONESHOT,
    })
}

/// This core's LAPIC register access, read from `PerCPU` with one GS-relative load (no `Once`, no function pointer).
///
/// # Safety
///
/// `per_cpu_init` has run on the calling core (GS points at its `PerCPU`).
#[inline(always)]
unsafe fn current_regs() -> LapicRegs {
    let raw: u64;
    // SAFETY: the caller guarantees GS base points at this core's `PerCPU` (`repr(C)`), whose `lapic_regs` field is an
    // initialized, never-mutated u64 at this offset.
    unsafe {
        asm!(
            "mov {raw}, qword ptr gs:[{offset}]",
            raw = out(reg) raw,
            offset = const offset_of!(PerCPU, lapic_regs),
            options(nostack, preserves_flags, readonly),
        );
    }
    LapicRegs(raw)
}

/// Signals end-of-interrupt to this core's LAPIC: one load of the mode and one WRMSR (x2APIC) or MMIO write (xAPIC).
/// Touches no Rust-visible state, so it is fine from any handler, nested or not.
///
/// # Safety
///
/// `per_cpu_init` has run on this core. That holds in every LAPIC interrupt handler: interrupts are first enabled at
/// the end of `per_cpu_init`.
#[inline(always)]
pub unsafe fn end_of_interrupt() {
    // SAFETY: the caller guarantees `per_cpu_init` ran here, so the mode is this core's; writing 0 to the EOI register
    // only retires the highest-priority in-service interrupt.
    unsafe { current_regs().write(EOI, 0) }
}

/// Reads this core's LAPIC error status register.
///
/// The ESR is written (with 0) before the read: per the SDM ("Error Handling" in the APIC chapter), a write latches
/// the errors detected since the last write into the readable ESR; without it the read returns stale contents. This
/// also clears the errors it returns.
///
/// # Safety
///
/// `per_cpu_init` has run on this core.
pub unsafe fn read_lapic_error_status_register() -> u32 {
    // SAFETY: the caller guarantees `per_cpu_init` ran here. Writing 0 only latches and clears the error bits.
    unsafe {
        let regs = current_regs();
        regs.write(ESR, 0);
        regs.read(ESR)
    }
}

/// A core's mutable LAPIC state. Only ever reached through `per_cpu::with_local_apic` (interrupts disabled, current
/// core only), so `&mut self` here is unique. `!Send`/`!Sync` (through `LocalApic`): it can't leave its core.
pub struct LapicState {
    lapic: LocalApic,
    regs: LapicRegs,
    /// LVT Timer value last written by `arm_oneshot`, so re-arming with the same vector and mode skips that write (a
    /// VM exit under KVM). `None` after anything else (calibration) touched the register.
    lvt_timer: Option<u32>,
    /// CPUID.01H:ECX[24]: the LAPIC timer supports TSC-deadline mode.
    tsc_deadline: bool,
    /// Bumped by everything that programs the timer (`arm_oneshot`, `disarm`, `measure_timer_hz`), so a user that
    /// caches "armed for deadline D" (the reactor) can tell whether anyone touched the timer since its own arming.
    timer_epoch: u64,
    /// The longest delay `arm_oneshot` arms for: [`MAX_ONESHOT`] (a test may shorten it).
    max_oneshot: Duration,
}

impl LapicState {
    pub fn regs(&self) -> LapicRegs {
        self.regs
    }

    /// How many times the timer was programmed (armed, disarmed or calibrated) on this core: equal values mean nothing
    /// touched the timer in between.
    pub fn timer_epoch(&self) -> u64 {
        self.timer_epoch
    }

    /// Whether `arm_oneshot` uses TSC-deadline mode (otherwise a one-shot count from the calibrated timer frequency).
    pub fn uses_tsc_deadline(&self) -> bool {
        self.tsc_deadline
    }

    /// Test hook: switch `arm_oneshot` between TSC-deadline and count mode, so both paths run on any CPU. Disarms.
    #[cfg(test)]
    pub fn set_uses_tsc_deadline(&mut self, on: bool) {
        assert!(!on || CpuId::new().get_feature_info().is_some_and(|f| f.has_tsc_deadline()), "no TSC-deadline mode");
        self.disarm();
        self.tsc_deadline = on;
    }

    /// Test hook: the longest delay `arm_oneshot` arms for on this core, instead of [`MAX_ONESHOT`] (so a test sees
    /// the early fires of a longer one within milliseconds); the value before.
    #[cfg(test)]
    pub fn set_max_oneshot(&mut self, max: Duration) -> Duration {
        core::mem::replace(&mut self.max_oneshot, max)
    }

    /// Measures the LAPIC timer's input clock (before the divider) against the TSC over `window`: masked one-shot,
    /// divide by 16, initial count `u32::MAX`, then reads the current count. Leaves the timer masked and stopped.
    /// `None` before `time::init`, or if the counter ran out or nothing was counted (`window` too long or the timer
    /// not running).
    ///
    /// Each TSC timestamp is the midpoint of reads taken just before and after the LAPIC access, which halves the
    /// error a VM exit on that access adds.
    pub fn measure_timer_hz(&mut self, window: Duration, tsc_hz: u64) -> Option<u64> {
        let window_ticks = time::nanos_to_tsc(window);
        if window_ticks == 0 {
            return None;
        }
        self.lvt_timer = None;
        self.timer_epoch += 1;
        // SAFETY: `&mut self` is this core's state (see the type docs). Masking the timer, setting one-shot mode and
        // the divider, and loading a count only affect this core's LAPIC timer, which nothing else is using while it
        // is masked; the count is cleared again before returning.
        let (start_tsc, end_tsc, remaining) = unsafe {
            self.lapic.disable_timer();
            self.lapic.set_timer_mode(TimerMode::OneShot);
            self.lapic.set_timer_divide(TimerDivide::Div16);
            let before = time::tsc::read();
            self.lapic.set_timer_initial(u32::MAX);
            let after = time::tsc::read();
            let start = before + (after - before) / 2;
            while time::tsc::read().wrapping_sub(start) < window_ticks {
                core::hint::spin_loop();
            }
            let before = time::tsc::read();
            let remaining = self.lapic.timer_current();
            let after = time::tsc::read();
            self.lapic.set_timer_initial(0);
            (start, before + (after - before) / 2, remaining)
        };
        let counted = u64::from(u32::MAX - remaining);
        if remaining == 0 || counted == 0 {
            return None;
        }
        timeconv::hz_from_ratio(counted * TIMER_DIVIDE, end_tsc - start_tsc, tsc_hz)
    }

    /// Arms this core's LAPIC timer to raise `vector` once, `delay` from now, replacing any earlier arming. Uses
    /// TSC-deadline mode when supported (exact, in TSC ticks), otherwise a one-shot count at the calibrated frequency
    /// (rounded up, so it does not fire early by more than the calibration error).
    ///
    /// A `delay` longer than [`MAX_ONESHOT`] is clamped to it, in both modes, and in count mode a count beyond
    /// `u32::MAX` (about 69 s at KVM's 1 GHz / 16) too: the timer then fires early, and the caller arms again (the
    /// reactor does at its next sleep). Without the clamp the TSC ticks of a delay of centuries saturate, and their
    /// sum with the TSC wraps into the past: a timer that fires at once, at every sleep.
    ///
    /// `vector` must have an IDT handler that ends with an EOI.
    ///
    /// # Panics
    ///
    /// In count mode, if `time::init_lapic_timer` has not run.
    pub fn arm_oneshot(&mut self, vector: u8, delay: Duration) {
        debug_assert!(vector >= 32, "vectors 0..32 are exceptions");
        let delay = delay.min(self.max_oneshot);
        let mode = if self.tsc_deadline { LVT_MODE_TSC_DEADLINE } else { LVT_MODE_ONE_SHOT };
        let lvt = u32::from(vector) | mode;
        self.timer_epoch += 1;
        if self.lvt_timer != Some(lvt) {
            // SAFETY: `&mut self` is this core's state. Programming the LVT Timer (unmasked, `vector`, one-shot or
            // TSC-deadline) only affects this core's timer interrupt; the caller provides a handler for `vector`.
            unsafe { self.regs.write(LVT_TIMER, lvt) };
            if self.tsc_deadline {
                // SDM Vol. 3A, "TSC-Deadline Mode": in xAPIC mode the LVT write is a memory write that WRMSR does not
                // wait for, and a deadline written before the mode switch is ignored. MFENCE orders them (Linux does
                // the same). Harmless in x2APIC mode.
                // SAFETY: MFENCE has no operands and only orders memory accesses.
                unsafe { asm!("mfence", options(nostack, preserves_flags)) };
            }
            self.lvt_timer = Some(lvt);
        }
        if self.tsc_deadline {
            // `max(1)`: 0 would disarm instead. The sum cannot wrap for centuries: `delay` is at most `max_oneshot`
            // (the TSC counts from the last reset, and ten minutes of ticks are far from `u64::MAX`).
            let deadline = time::tsc::read().wrapping_add(time::nanos_to_tsc(delay)).max(1);
            // SAFETY: TSC-deadline mode is supported (CPUID) and selected in the LVT above; writing the deadline MSR
            // only schedules this core's timer interrupt.
            unsafe { Msr::new(IA32_TSC_DEADLINE_MSR).write(deadline) };
        } else {
            let count = time::nanos_to_lapic_counts(delay).saturating_add(1).min(u64::from(u32::MAX)) as u32;
            // SAFETY: `&mut self` is this core's state; in one-shot mode writing the initial count (nonzero) starts
            // the countdown that raises the LVT vector once.
            unsafe { self.regs.write(TIMER_INITIAL_COUNT, count) };
        }
    }

    /// Cancels a pending `arm_oneshot` (an interrupt already pending in the IRR is still delivered).
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests; the reactor lets a stale arming fire instead"))]
    pub fn disarm(&mut self) {
        // SAFETY: `&mut self` is this core's state. A zero deadline / zero count stops this core's timer; masking it
        // too means a later mode change can't fire it by accident.
        unsafe {
            if self.tsc_deadline {
                Msr::new(IA32_TSC_DEADLINE_MSR).write(0);
            }
            self.regs.write(TIMER_INITIAL_COUNT, 0);
            self.regs.write(LVT_TIMER, u32::from(TIMER_VECTOR) | LVT_MASKED);
        }
        self.lvt_timer = None;
        self.timer_epoch += 1;
    }

    /// Sends a fixed IPI with `vector` to this core. x2APIC: the SELF IPI MSR (one WRMSR). xAPIC: `write_icr` with
    /// the "self" shorthand (the destination is ignored).
    ///
    /// `vector` must have an IDT handler that ends with an EOI.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub fn send_self_ipi(&mut self, vector: u8) {
        debug_assert!(vector >= 32, "vectors 0..32 are exceptions");
        if self.regs.is_x2apic() {
            // SAFETY: x2APIC mode; the SELF IPI MSR only raises `vector` on this core, which has a handler for it.
            unsafe { Msr::new(X2APIC_SELF_IPI_MSR).write(u64::from(vector)) }
        } else {
            self.write_icr(0, u32::from(vector) | ICR_LEVEL_ASSERT | ICR_SHORTHAND_SELF);
        }
    }

    /// Sends a fixed IPI with `vector` to the core with APIC ID `dest` (physical destination, no shorthand).
    ///
    /// `vector` must have an IDT handler that ends with an EOI on the target.
    pub fn send_ipi(&mut self, dest: u32, vector: u8) {
        debug_assert!(vector >= 32, "vectors 0..32 are exceptions");
        self.write_icr(dest, u32::from(vector) | ICR_LEVEL_ASSERT);
    }

    /// Writes the interrupt command register: `low` (vector, delivery mode, level, shorthand, ...) and the physical
    /// destination APIC ID `dest`, in the layout of this core's mode. x2APIC: MFENCE; LFENCE (so earlier stores are
    /// visible to the target first), then one 64-bit WRMSR to 0x830 with `dest` in bits 63:32. xAPIC: `dest` into
    /// bits 31:24 of the high dword (0x310) first, since writing the low dword (0x300) sends the IPI; then waits
    /// (bounded) until the delivery status clears, as the SDM asks before the next ICR write. xAPIC MMIO writes are
    /// uncached and already ordered after earlier stores, so they need no fence. (The `x2apic` crate's `send_ipi` puts the xAPIC destination in bits 7:0 of the high dword.)
    ///
    /// # Panics
    ///
    /// xAPIC: if `dest` does not fit in 8 bits, or the LAPIC never accepts the IPI.
    pub fn write_icr(&mut self, dest: u32, low: u32) {
        if self.regs.is_x2apic() {
            // SAFETY: MFENCE; LFENCE only order memory accesses and instruction execution. A WRMSR to the x2APIC ICR
            // is not serializing and may run before earlier stores are globally visible (SDM Vol. 3A, "x2APIC
            // Register Address Space"), so the target could miss data written for it; this is Linux's
            // `weak_wrmsr_fence`. No `nomem`: it is also a compiler barrier for those stores.
            unsafe { asm!("mfence", "lfence", options(nostack, preserves_flags)) };
            // SAFETY: x2APIC mode, where the ICR is the 64-bit MSR 0x830; `&mut self` is this core's state, and the
            // caller chose the IPI (its target must handle it).
            unsafe { Msr::new(ICR_LOW.msr).write((u64::from(dest) << 32) | u64::from(low)) };
            return;
        }
        let dest = u8::try_from(dest).expect("xAPIC destinations are 8-bit APIC IDs");
        let base = self.regs.0;
        // SAFETY: xAPIC mode with the register page mapped at `base`; 0x310 is the ICR high dword (writing it sends
        // nothing), and writing the low dword sends the IPI the caller chose.
        unsafe {
            ((base + XAPIC_ICR_HIGH_OFFSET) as *mut u32).write_volatile(u32::from(dest) << 24);
            self.regs.write(ICR_LOW, low);
        }
        for _ in 0..1_000_000 {
            // SAFETY: reading the ICR has no side effect.
            if unsafe { self.regs.read(ICR_LOW) } & ICR_DELIVERY_PENDING == 0 {
                return;
            }
            core::hint::spin_loop();
        }
        panic!("IPI (ICR low {low:#x}, destination {dest}) was never accepted by the LAPIC");
    }

    /// Whether `vector` is in service on this core (its handler started and has not sent an EOI yet).
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub fn is_in_service(&self, vector: u8) -> bool {
        let word = u32::from(vector / 32);
        let reg = Reg { msr: ISR0.msr + word, mmio: ISR0.mmio + 0x10 * u64::from(word) };
        // SAFETY: `self` is this core's state; ISR words 0..8 are readable and reading them has no side effect.
        unsafe { self.regs.read(reg) & (1 << (vector % 32)) != 0 }
    }
}

#[cfg(test)]
mod tests {
    use core::{
        sync::atomic::{Ordering, compiler_fence},
        time::Duration,
    };

    use x86_64::instructions::interrupts::without_interrupts;

    use crate::{
        cpu::{
            idt::{TEST_IPI_NO_EOI_VECTOR, TEST_IPI_VECTOR, TIMER_VECTOR, test_ipi_count, test_ipi_no_eoi_count},
            per_cpu::{get_cpu_info, with_local_apic},
            smp::call::run_on,
        },
        time,
    };

    /// Spins (interrupts enabled) until `done()` or `timeout`; returns `done()`.
    fn wait_for(timeout: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = time::now() + timeout;
        while !done() {
            if time::now() > deadline {
                return done();
            }
            core::hint::spin_loop();
        }
        true
    }

    fn with_lapic<R>(f: impl FnOnce(&mut super::LapicState) -> R) -> R {
        // SAFETY: tests run on the BSP after `per_cpu_init`, and `f` does not re-enter `with_local_apic`.
        unsafe { with_local_apic(f) }
    }

    /// The mode stored in `PerCPU` (read by EOI through GS) matches the LAPIC's.
    #[test_case]
    fn per_cpu_lapic_mode_matches_the_hardware() {
        // SAFETY: tests run on the BSP after `per_cpu_init`.
        let stored = unsafe { get_cpu_info() }.lapic_regs;
        assert_eq!(stored, super::LapicRegs::current());
        // SAFETY: as above.
        assert_eq!(unsafe { super::current_regs() }, stored);
        with_lapic(|lapic| assert_eq!(lapic.regs(), stored));
    }

    /// The xAPIC register page is mapped uncached outside the physical-memory window (roadmap 3.1), at the MADT's
    /// physical address, and in xAPIC mode that mapping is what `PerCPU` and EOI use.
    #[test_case]
    fn xapic_page_is_mapped_uncached() {
        let virt = super::get_lapic_virt().expect("LAPIC page not mapped");
        let phys = super::lapic_phys().expect("no LAPIC address");
        crate::memory::vmm::assert_uncached_mmio(virt, super::XAPIC_PAGE_SIZE);
        assert_eq!(crate::memory::vmm::translate(virt).map(|t| t.0), Some(phys));
        assert_ne!(virt, crate::memory::mapping::phys_to_virt(phys), "LAPIC reached through the window");
        // SAFETY: tests run on the BSP after `per_cpu_init`.
        let regs = unsafe { get_cpu_info() }.lapic_regs;
        if !regs.is_x2apic() {
            assert_eq!(regs.0, virt.as_u64());
        }
    }

    /// With nothing in service the LAPIC ignores an EOI; this only shows the register write doesn't fault.
    #[test_case]
    fn end_of_interrupt_register_is_writable() {
        // SAFETY: tests run after `per_cpu_init`.
        unsafe {
            super::end_of_interrupt();
            super::end_of_interrupt();
        }
    }

    /// Two self-IPIs to a vector whose handler counts and EOIs: both arrive, and the vector is not left in service.
    /// Without a working EOI the first stays in service and blocks the second (see the next test).
    #[test_case]
    fn self_ipis_are_delivered_and_eoi_retires_them() {
        let before = test_ipi_count();
        for n in 1..=2 {
            with_lapic(|lapic| lapic.send_self_ipi(TEST_IPI_VECTOR));
            assert!(wait_for(Duration::from_millis(500), || test_ipi_count() == before + n), "self-IPI {n} lost");
            assert!(!with_lapic(|lapic| lapic.is_in_service(TEST_IPI_VECTOR)), "EOI did not retire IPI {n}");
        }
    }

    /// `write_icr` with no shorthand and this core's own APIC ID as the physical destination delivers the IPI here:
    /// checks the destination lands in the right ICR bits for the active mode (63:32 x2APIC, 63:56 xAPIC).
    #[test_case]
    fn icr_ipi_to_own_apic_id_is_delivered() {
        let own_id = crate::cpu::current_apic_id().expect("CPUID reports no APIC ID");
        let before = test_ipi_count();
        with_lapic(|lapic| lapic.write_icr(own_id, u32::from(TEST_IPI_VECTOR) | super::ICR_LEVEL_ASSERT));
        assert!(wait_for(Duration::from_millis(500), || test_ipi_count() == before + 1), "IPI to APIC {own_id} lost");
    }

    /// Negative control for `self_ipis_are_delivered_and_eoi_retires_them`: a handler that skips the EOI leaves its vector in service, and a second
    /// IPI to it stays pending until `end_of_interrupt` is called from here.
    #[test_case]
    fn missing_eoi_blocks_the_next_ipi_until_end_of_interrupt() {
        let before = test_ipi_no_eoi_count();
        with_lapic(|lapic| lapic.send_self_ipi(TEST_IPI_NO_EOI_VECTOR));
        assert!(wait_for(Duration::from_millis(500), || test_ipi_no_eoi_count() == before + 1), "first IPI lost");
        assert!(with_lapic(|lapic| lapic.is_in_service(TEST_IPI_NO_EOI_VECTOR)));

        with_lapic(|lapic| lapic.send_self_ipi(TEST_IPI_NO_EOI_VECTOR));
        assert!(
            !wait_for(Duration::from_millis(20), || test_ipi_no_eoi_count() == before + 2),
            "the second IPI was delivered although the first was never EOI'd"
        );

        // Retire the first: the pending second is delivered (and also left in service), then retire that one too.
        compiler_fence(Ordering::SeqCst);
        // SAFETY: tests run after `per_cpu_init`; the in-service vector is the test vector, nothing else.
        without_interrupts(|| unsafe { super::end_of_interrupt() });
        assert!(wait_for(Duration::from_millis(500), || test_ipi_no_eoi_count() == before + 2), "EOI did not unblock");
        // SAFETY: as above.
        without_interrupts(|| unsafe { super::end_of_interrupt() });
        assert!(!with_lapic(|lapic| lapic.is_in_service(TEST_IPI_NO_EOI_VECTOR)));
    }

    /// On an AP, through `run_on`: arms this core's LAPIC timer (the real `TIMER_VECTOR`, counted in `PerCPU`) once in
    /// the default mode and once in count mode, which uses the frequency calibrated on the BSP. Returns how many timer
    /// interrupts this core counted.
    fn timer_fires_here(_: usize) -> u64 {
        // SAFETY: runs on an AP through `run_on`, so this core finished `per_cpu_init`.
        let counter = &unsafe { get_cpu_info() }.timer_interrupts;
        let before = counter.load(Ordering::Relaxed);
        // SAFETY: as above; the closures do not re-enter `with_local_apic`.
        let deadline_mode = unsafe { with_local_apic(|lapic| lapic.uses_tsc_deadline()) };
        for (round, use_deadline) in [(1, deadline_mode), (2, false)] {
            // SAFETY: as above.
            unsafe {
                with_local_apic(|lapic| {
                    if lapic.uses_tsc_deadline() != use_deadline {
                        lapic.set_uses_tsc_deadline(use_deadline);
                    }
                    lapic.arm_oneshot(TIMER_VECTOR, Duration::from_millis(1));
                })
            };
            assert!(
                wait_for(Duration::from_millis(500), || counter.load(Ordering::Relaxed) >= before + round),
                "CPU {}: timer interrupt {round} (TSC-deadline {use_deadline}) never came",
                crate::cpu::get_cpu_id()
            );
        }
        // SAFETY: as above.
        unsafe {
            with_local_apic(|lapic| {
                lapic.disarm();
                if deadline_mode {
                    lapic.set_uses_tsc_deadline(true);
                }
            })
        };
        counter.load(Ordering::Relaxed) - before
    }

    #[test_case]
    fn lapic_timer_fires_on_each_ap_and_counts_there() {
        let cpus = crate::cpu::CPU_MAP.get().expect("CPU map").len();
        assert!(cpus >= 2, "no APs: the test is vacuous");
        // SAFETY: tests run on the BSP after `per_cpu_init`.
        let bsp = &unsafe { get_cpu_info() }.timer_interrupts;
        for cpu in 1..cpus {
            let bsp_before = bsp.load(Ordering::Relaxed);
            let fired = run_on(cpu, timer_fires_here, 0).expect("call failed");
            assert_eq!(fired, 2, "CPU {cpu} counted {fired} timer interrupts for 2 one-shots");
            assert_eq!(bsp.load(Ordering::Relaxed), bsp_before, "the AP's timer interrupt reached the BSP");
        }
    }
}
