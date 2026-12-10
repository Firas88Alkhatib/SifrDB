//! The ACPI power-management timer: a free-running 3.579545 MHz counter, 24 or 32 bits wide, at an I/O port given by
//! the FADT (ACPI spec, "Power Management Timer"; FADT `PM_TMR_BLK`/`X_PM_TMR_BLK`, flag `TMR_VAL_EXT`). Used to
//! calibrate the TSC when no CPUID leaf gives its frequency, and by tests as an independent clock.

use acpi_crate::{address::AddressSpace, sdt::fadt::Fadt};
use spin::Once;
use timeconv::{PM_TIMER_HZ, pm_timer_delta};
use x86_64::instructions::{interrupts::without_interrupts, port::Port};

use crate::{acpi::get_acpi, time::tsc};

#[derive(Clone, Copy, Debug)]
pub struct PmTimer {
    port: u16,
    /// 24 or 32.
    bits: u32,
}

static PM_TIMER: Once<Result<PmTimer, &'static str>> = Once::new();

/// The PM timer described by the FADT, looked up once.
pub fn get() -> Result<PmTimer, &'static str> {
    *PM_TIMER.call_once(PmTimer::from_fadt)
}

impl PmTimer {
    fn from_fadt() -> Result<PmTimer, &'static str> {
        let mapping = get_acpi().find_table::<Fadt>().ok_or("no FADT")?;
        let fadt = mapping.get();
        // `flags` is in a packed struct: copy it out before calling `&self` methods.
        let flags = fadt.flags;
        if flags.system_is_hw_reduced_acpi() {
            // FADT flag HW_REDUCED_ACPI (bit 20): the fixed hardware, PM timer included, is absent even if a block is
            // listed (ACPI spec, "Hardware-Reduced ACPI").
            return Err("hardware-reduced ACPI: no PM timer");
        }
        let block = fadt.pm_timer_block().map_err(|_| "invalid PM timer block in the FADT")?.ok_or("no PM timer")?;
        if block.address_space != AddressSpace::SystemIo {
            // Only seen on hardware-reduced platforms, which have no PM timer at all; not worth supporting yet.
            return Err("PM timer is not in I/O space");
        }
        let port = u16::try_from(block.address).map_err(|_| "PM timer port is beyond 0xFFFF")?;
        Ok(PmTimer { port, bits: if flags.pm_timer_is_32_bit() { 32 } else { 24 } })
    }

    pub fn port(self) -> u16 {
        self.port
    }

    pub fn bits(self) -> u32 {
        self.bits
    }

    /// The raw counter (only the low `bits` are meaningful; `timeconv::pm_timer_delta` masks the rest).
    #[inline]
    pub fn read(self) -> u32 {
        // SAFETY: the port is the FADT's PM timer register, a read-only 32-bit counter; reading it has no side effect
        // and touches no memory.
        unsafe { Port::<u32>::new(self.port).read() }
    }

    /// Ticks from `earlier` to `later` (two `read`s less than one wrap apart: 4.7 s at 24 bits).
    pub fn delta(self, earlier: u32, later: u32) -> u32 {
        pm_timer_delta(earlier, later, self.bits)
    }

    /// A PM timer reading and the TSC at that moment: the midpoint of TSC reads just before and after the port read,
    /// which halves the error added by the port access (a VM exit under KVM).
    fn sample(self) -> (u64, u32) {
        let before = tsc::read();
        let pm = self.read();
        let after = tsc::read();
        (before + (after - before) / 2, pm)
    }

    /// The TSC frequency measured over one `window_ns` window, with interrupts disabled. `None` if the PM timer does
    /// not advance (the wait is bounded as if the TSC ran at 40 GHz) or the ratio is degenerate.
    pub fn measure_tsc_hz(self, window_ns: u64) -> Option<u64> {
        let window_pm = (PM_TIMER_HZ * window_ns / 1_000_000_000).max(1);
        // 4x the TSC ticks of the window at the 10 GHz plausibility limit.
        let give_up_after = window_ns.saturating_mul(40);
        without_interrupts(|| {
            let (tsc0, pm0) = self.sample();
            loop {
                let (tsc1, pm1) = self.sample();
                let elapsed_pm = u64::from(self.delta(pm0, pm1));
                if elapsed_pm >= window_pm {
                    return timeconv::hz_from_ratio(tsc1 - tsc0, elapsed_pm, PM_TIMER_HZ);
                }
                if tsc1 - tsc0 > give_up_after {
                    return None;
                }
                core::hint::spin_loop();
            }
        })
    }

    /// Nanoseconds from `earlier` to `later` (a delta of at most 2^32 ticks, so the product fits).
    pub fn delta_nanos(self, earlier: u32, later: u32) -> u64 {
        u64::from(self.delta(earlier, later)) * 1_000_000_000 / PM_TIMER_HZ
    }
}
