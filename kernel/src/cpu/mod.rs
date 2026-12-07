use raw_cpuid::CpuId;
use spin::Once;
use x86_64::{
    VirtAddr,
    registers::{
        control::{Cr4, Cr4Flags},
        model_specific::GsBase,
        segmentation::{GS, Segment64},
    },
};

use crate::{
    acpi::{for_each_lapic_id, get_cpu_count},
    memory::boot_frame_allocator::BootFrameAllocator,
};

mod gdt;
mod idt;
mod lapic;
pub mod per_cpu;

/// `repr(transparent)`: `get_cpu_id` reads it as a plain `usize` at `gs:[0]`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuID(usize);
impl CpuID {
    pub const fn new(cpu_id: usize) -> Self {
        Self(cpu_id)
    }
    #[inline]
    pub const fn as_usize(self) -> usize {
        self.0
    }
}
#[repr(C)]
pub struct CpuEntry {
    pub cpu_id: CpuID,
    pub apic_id: u32,
}

static CPU_MAP: Once<&'static [CpuEntry]> = Once::new();

static GS_BASE_ACCESS: Once<GsBaseAccess> = Once::new();

struct GsBaseAccess {
    read: fn() -> VirtAddr,
    write: fn(virt_addr: VirtAddr),
}

pub fn get_gs_base() -> VirtAddr {
    (GS_BASE_ACCESS.get().expect("failed to get gs base access").read)()
}

pub fn set_gs_base(value: VirtAddr) {
    let has_fsgsbase = CpuId::new().get_extended_feature_info().map(|ext| ext.has_fsgsbase()).unwrap_or(false);

    if has_fsgsbase {
        unsafe { Cr4::update(|f| f.insert(Cr4Flags::FSGSBASE)) }
    }

    let gs_base_access = GS_BASE_ACCESS.call_once(|| {
        if has_fsgsbase {
            GsBaseAccess { read: || GS::read_base(), write: |v| unsafe { GS::write_base(v) } }
        } else {
            GsBaseAccess { read: || GsBase::read(), write: |v| GsBase::write(v) }
        }
    });

    (gs_base_access.write)(value)
}

pub fn halt_loop() -> ! {
    loop {
        x86_64::instructions::hlt()
    }
}

/// Index of the executing core, read from `gs:[0]`. GS must point at this core's `CpuEntry` or `PerCPU`
/// (`set_cpu_index` / `per_cpu_init`); both start with the index.
#[inline(always)]
pub fn get_cpu_id() -> usize {
    // SAFETY: GS base points at a `'static` `CpuEntry` or `PerCPU` whose first field is a `CpuIndex`,
    // so it is a valid, initialized `CpuIndex`.
    unsafe { *get_gs_base().as_ptr::<CpuID>() }.as_usize()
}

pub fn current_apic_id() -> Option<u32> {
    let cpuid = CpuId::new();
    cpuid
        .get_extended_topology_info()
        .and_then(|mut levels| levels.next())
        .map(|level| level.x2apic_id())
        .or_else(|| cpuid.get_feature_info().map(|f| f.initial_local_apic_id() as u32))
}

pub fn init_cpu_map(bfa: &mut BootFrameAllocator) -> Result<(), &'static str> {
    let bsp_lapic_id = current_apic_id().ok_or("CPUID reports no APIC ID")?;
    let cpu_count = get_cpu_count()?;

    let cpu_map = bfa.alloc_slice::<CpuEntry>(cpu_count).ok_or("Failed to allocate CPU map")?;

    cpu_map[0].write(CpuEntry { cpu_id: CpuID::new(0), apic_id: bsp_lapic_id });

    let mut index = 1;
    for_each_lapic_id(|apic_id| {
        if apic_id == bsp_lapic_id {
            return;
        }

        if let Some(slot) = cpu_map.get_mut(index) {
            slot.write(CpuEntry { cpu_id: CpuID::new(index), apic_id });
        }
        index += 1;
    })?;

    if index != cpu_count {
        return Err("CPU count changed while reading the MADT");
    }

    // SAFETY: all `cpu_count` elements were written by the loop above.
    CPU_MAP.call_once(|| unsafe { cpu_map.assume_init_mut() });

    set_cpu_id(CpuID::new(0))
}

/// Points GS at this core's entry, so `get_cpu_id` works before `PerCPU` exists.
pub fn set_cpu_id(cpu_id: CpuID) -> Result<(), &'static str> {
    let entry: &'static CpuEntry = CPU_MAP
        .get()
        .ok_or("CPU map not initialized")?
        .iter()
        .find(|e| e.cpu_id == cpu_id)
        .ok_or("CPU ID not in CPU map")?;

    set_gs_base(VirtAddr::from_ptr(entry));
    Ok(())
}

pub fn get_cpu_id_by_lapic_id(apic_id: u32) -> Option<CpuID> {
    CPU_MAP.get()?.iter().find(|e| e.apic_id == apic_id).map(|e| e.cpu_id)
}
