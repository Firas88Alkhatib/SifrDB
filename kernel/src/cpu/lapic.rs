use crate::{
    acpi::get_acpi,
    cpu::idt::{APIC_ERROR_VECTOR, SPURIOUS_VECTOR, TIMER_VECTOR},
    memory,
};

use acpi_crate::sdt::madt::{Madt, MadtEntry};
use core::ptr::{read_volatile, write_volatile};
use raw_cpuid::CpuId;

use spin::Once;
use x2apic::lapic::{LocalApic, LocalApicBuilder, TimerDivide, TimerMode};
use x86_64::{PhysAddr, VirtAddr, instructions::interrupts::without_interrupts, registers::model_specific::Msr};

// Register addresses: Intel SDM Vol. 3, "Local APIC Register Address Map" (xAPIC MMIO offsets) and "Local APIC
// Register Address Map Supported by x2APIC" (MSRs).
/// x2APIC EOI register (MSR) and its xAPIC MMIO offset.
const X2APIC_EOI_MSR: u32 = 0x80B;
const XAPIC_EOI_OFFSET: u64 = 0xB0;
/// x2APIC error status register (MSR) and its xAPIC MMIO offset.
const X2APIC_ESR_MSR: u32 = 0x828;
const XAPIC_ESR_OFFSET: u64 = 0x280;

static LAPIC_VIRT_ADDR: Once<VirtAddr> = Once::new();
static IS_X2APIC: Once<bool> = Once::new();

fn get_lapic_virt() -> VirtAddr {
    *LAPIC_VIRT_ADDR.call_once(|| {
        let binding = get_acpi().find_table::<Madt>().expect("Cannot read MADT table");
        let madt = binding.get();

        let lapic_phys_addr = madt
            .entries()
            .find_map(|e| match e {
                MadtEntry::LocalApicAddressOverride(o) => Some(o.local_apic_address),
                _ => None,
            })
            .unwrap_or(madt.local_apic_address as u64);
        memory::mapping::phys_to_virt(PhysAddr::new(lapic_phys_addr))
    })
}

pub fn new_lapic() -> Result<LocalApic, &'static str> {
    let mut lapic = LocalApicBuilder::new()
        .timer_vector(TIMER_VECTOR as usize)
        .error_vector(APIC_ERROR_VECTOR as usize)
        .spurious_vector(SPURIOUS_VECTOR as usize)
        .set_xapic_base(get_lapic_virt().as_u64())
        .timer_initial(u32::MAX)
        .timer_divide(TimerDivide::Div16)
        .timer_mode(TimerMode::Periodic)
        .build()?;

    // SAFETY: the builder configured this core's LAPIC at its MADT base (mapped through the physical-memory window);
    // enabling it with interrupts off means no LAPIC interrupt arrives before the timer is disabled again.
    without_interrupts(|| unsafe {
        lapic.enable();
        // lapi.enable() will enable the timer also
        // we need to disable the timer since it will try to access
        // the scheduler while it is not initialized yet
        lapic.disable_timer();
    });

    Ok(lapic)
}

pub fn is_x2apic() -> bool {
    *IS_X2APIC.call_once(|| CpuId::new().get_feature_info().map(|f| f.has_x2apic()).unwrap_or(false))
}

/// Reads this core's LAPIC error status register. Only after `new_lapic` ran on this core. Uses the same mode as the
/// `x2apic` crate, which also picks x2APIC exactly when CPUID reports it.
///
/// The ESR is written (with 0) before the read: per the SDM ("Error Handling" in the APIC chapter), a write latches
/// the errors detected since the last write into the readable ESR; without it the read returns stale contents. This
/// also clears the errors it returns.
pub fn read_lapic_error_status_register() -> u32 {
    if is_x2apic() {
        let mut esr = Msr::new(X2APIC_ESR_MSR);
        // SAFETY: `new_lapic` switched this core's LAPIC to x2APIC mode, where MSR 0x828 is the ESR. Writing 0 only
        // latches and clears the error bits; reading has no side effect. The ESR is 32 bits, so truncation is lossless.
        unsafe {
            esr.write(0);
            esr.read() as u32
        }
    } else {
        let addr = (get_lapic_virt() + XAPIC_ESR_OFFSET).as_mut_ptr::<u32>();
        // SAFETY: the LAPIC register page is mapped at `get_lapic_virt()` (initialized by `new_lapic`), and offset
        // 0x280 is the 32-bit ESR; writing 0 only latches and clears the error bits, reading has no side effect.
        unsafe {
            write_volatile(addr, 0);
            read_volatile(addr)
        }
    }
}

/// Writes 0 to this core's LAPIC EOI register. Only after `new_lapic` ran on this core (no LAPIC interrupt can arrive
/// before). Touches no Rust-visible state, so it is sound from any interrupt handler, nested or not.
pub fn end_of_interrupt() {
    if is_x2apic() {
        // SAFETY: `new_lapic` switched this core's LAPIC to x2APIC mode, where MSR 0x80B is the EOI register; writing 0
        // only acknowledges the highest-priority in-service interrupt.
        unsafe { Msr::new(X2APIC_EOI_MSR).write(0) }
    } else {
        let addr = (get_lapic_virt() + XAPIC_EOI_OFFSET).as_mut_ptr::<u32>();
        // SAFETY: the LAPIC register page is mapped at `get_lapic_virt()` (initialized by `new_lapic`), and offset
        // 0xB0 is the 32-bit EOI register; writing 0 only acknowledges the highest-priority in-service interrupt.
        unsafe { write_volatile(addr, 0) }
    }
}

#[cfg(test)]
mod tests {
    /// Only proves that the EOI path for the active mode (MSR 0x80B in x2APIC mode, MMIO 0xB0 otherwise) doesn't
    /// fault: with nothing in service the LAPIC ignores the write, so it can't show the EOI takes effect (that needs a
    /// self-IPI, roadmap 1.1).
    #[test_case]
    fn end_of_interrupt_register_is_writable() {
        super::end_of_interrupt();
        super::end_of_interrupt();
    }
}
