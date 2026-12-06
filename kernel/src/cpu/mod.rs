use x86_64::registers::model_specific::Msr;

use core::arch::x86_64::{__cpuid, __cpuid_count};

use crate::{
    acpi::{for_each_lapic_id, get_cpu_count},
    memory::boot_frame_allocator::BootFrameAllocator,
};

static CPU_MAP: spin::Once<&'static mut [u32]> = spin::Once::new();

pub fn halt_loop() -> ! {
    loop {
        x86_64::instructions::hlt()
    }
}

pub fn get_cpu_id() -> usize {
    info!("TODO use PerCPU GSBase");
    return 0;
}

pub fn is_bsp() -> bool {
    // SAFETY: IA32_APIC_BASE exists on every x86_64 CPU with a local APIC; reading it has no side effects.
    let apic_base = unsafe { Msr::new(0x1B).read() };
    apic_base & (1 << 8) != 0
}

/// APIC ID of the CPU executing this: the 32-bit x2APIC ID (CPUID leaf 0xB) when available,
/// otherwise the 8-bit initial APIC ID (CPUID leaf 1, EBX[31:24]).
pub fn current_apic_id() -> u32 {
    let max_leaf = __cpuid(0).eax;
    if max_leaf >= 0xB {
        let leaf_b = __cpuid_count(0xB, 0);
        if leaf_b.ebx != 0 {
            return leaf_b.edx;
        }
    }
    __cpuid(1).ebx >> 24
}

pub fn init_cpu_map(bfa: &mut BootFrameAllocator) -> Result<(), &'static str> {
    if !is_bsp() {
        return Err("Initializing CPU map on AP CPU");
    }

    let cpu_count = get_cpu_count()?;
    let cpu_map = bfa.alloc_slice::<u32>(cpu_count).ok_or("Failed to allocate CPU map")?;

    let bsp_apic_id = current_apic_id();
    cpu_map[0].write(bsp_apic_id);

    let mut index = 1;
    for_each_lapic_id(|id| {
        if id == bsp_apic_id {
            return;
        }

        if let Some(slot) = cpu_map.get_mut(index) {
            slot.write(id);
        }
        index += 1;
    })?;

    if index != cpu_count {
        return Err("CPU count changed while reading the MADT");
    }

    // SAFETY: all `cpu_count` elements were written by the loop above.
    CPU_MAP.call_once(|| unsafe { cpu_map.assume_init_mut() });
    Ok(())
}
