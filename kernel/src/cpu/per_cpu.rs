use alloc::boxed::Box;
use x2apic::lapic::LocalApic;

use x86_64::{VirtAddr, instructions::interrupts};

use crate::cpu::{CpuID, gdt::Gdt, get_cpu_id_by_lapic_id, get_gs_base, idt::get_idt, lapic::new_lapic, set_gs_base};

#[repr(C)]
pub struct PerCPU {
    /// Must stay the first field: `get_cpu_id` reads it at `gs:[0]`.
    pub id: CpuID,
    pub gdt: &'static Gdt,
    /// Read-only through `get_cpu_info`. EOI does not go through it (`lapic::end_of_interrupt`); operations that need
    /// the crate's `&mut self` API (e.g. timer setup) have no sound access path yet.
    pub lapic: LocalApic,
}

pub fn per_cpu_init() -> Result<(), &'static str> {
    let lapic = new_lapic()?;
    // SAFETY: `new_lapic` enabled this core's LAPIC, so its ID register can be read.
    let cpu_id = get_cpu_id_by_lapic_id(unsafe { lapic.id() }).ok_or("Failed to get CPU id")?;

    let gdt = Gdt::new();
    gdt.load();

    let static_per_cpu = Box::leak(Box::new(PerCPU { id: cpu_id, lapic, gdt }));
    set_gs_base(VirtAddr::from_ptr(static_per_cpu));

    get_idt().load();
    interrupts::enable();
    Ok(())
}

/// This core's `PerCPU`. Shared (`&`), never `&mut`: interrupt handlers on the same core may call this while ordinary
/// code holds the reference, so a `&mut` here would alias.
///
/// # Safety
///
/// Only after `per_cpu_init` has run on the calling core. Before that, GS points at this core's `CpuEntry`, which is
/// smaller than `PerCPU`, so the returned reference would cover memory that isn't a `PerCPU`.
#[cfg_attr(not(test), expect(dead_code, reason = "no non-test code reads PerCPU yet (EOI no longer needs it)"))]
pub unsafe fn get_cpu_info() -> &'static PerCPU {
    let base = get_gs_base();
    // SAFETY: the caller guarantees `per_cpu_init` ran on this core, so GS base points at this core's leaked `PerCPU`,
    // which lives forever and is never mutated after it is published; any number of shared references (including
    // from interrupt handlers) is fine.
    unsafe { &*base.as_ptr::<PerCPU>() }
}
