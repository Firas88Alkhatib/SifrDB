use alloc::boxed::Box;
use x2apic::lapic::LocalApic;

use x86_64::{VirtAddr, instructions::interrupts};

use crate::cpu::{CpuID, gdt::GDT, get_cpu_id_by_lapic_id, get_gs_base, idt::get_idt, lapic::new_lapic, set_gs_base};

#[repr(C)]
pub struct PerCPU {
    /// Must stay the first field: `get_cpu_id` reads it at `gs:[0]`.
    pub id: CpuID,
    pub gdt: &'static GDT,
    pub lapic: LocalApic,
    // pub scheduler: Scheduler,
}

pub fn per_cpu_init() -> Result<(), &'static str> {
    let lapic = new_lapic()?;
    let cpu_id = get_cpu_id_by_lapic_id(unsafe { lapic.id() }).ok_or("Failed to get CPU id")?;

    let gdt = GDT::new();
    gdt.load();

    let static_per_cpu = Box::leak(Box::new(PerCPU { id: cpu_id, lapic, gdt }));
    set_gs_base(VirtAddr::from_ptr(static_per_cpu));

    get_idt().load();
    interrupts::enable();
    Ok(())
}

pub fn get_cpu_info() -> &'static mut PerCPU {
    let base = get_gs_base();
    let cpu_data = unsafe { &mut *base.as_mut_ptr::<PerCPU>() };
    cpu_data
}
