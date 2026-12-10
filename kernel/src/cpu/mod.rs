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

pub(crate) mod gdt;
pub(crate) mod idt;
pub(crate) mod lapic;
pub mod per_cpu;
pub mod smp;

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
        // SAFETY: CPUID reports FSGSBASE, so setting CR4.FSGSBASE is valid; it only enables the rd/wr{fs,gs}base
        // instructions.
        unsafe { Cr4::update(|f| f.insert(Cr4Flags::FSGSBASE)) }
    }

    let gs_base_access = GS_BASE_ACCESS.call_once(|| {
        if has_fsgsbase {
            // SAFETY: CR4.FSGSBASE was set above. Callers only store a pointer to this core's `CpuEntry`/`PerCPU`.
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

#[cfg(test)]
mod tests {
    use super::{
        CPU_MAP, CpuID, current_apic_id, get_cpu_id, get_cpu_id_by_lapic_id,
        per_cpu::{PerCPU, get_cpu_info},
    };

    #[test_case]
    fn cpu_map_entry_zero_is_the_bsp() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        let bsp = current_apic_id().expect("CPUID reports no APIC ID");
        assert_eq!(map[0].cpu_id, CpuID::new(0));
        assert_eq!(map[0].apic_id, bsp);
        assert_eq!(get_cpu_id_by_lapic_id(bsp), Some(CpuID::new(0)));
    }

    #[test_case]
    fn cpu_map_ids_are_dense_and_apic_ids_unique() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        for (i, entry) in map.iter().enumerate() {
            assert_eq!(entry.cpu_id, CpuID::new(i), "CPU IDs must be 0..n in order");
            assert!(map[..i].iter().all(|e| e.apic_id != entry.apic_id), "APIC ID {} appears twice", entry.apic_id);
            assert_eq!(get_cpu_id_by_lapic_id(entry.apic_id), Some(entry.cpu_id));
        }
    }

    /// Counts the enabled LAPICs straight from the MADT (not through `for_each_lapic_id` / `get_cpu_count`, which
    /// built the map) and checks the map has one entry for each.
    #[test_case]
    fn cpu_map_covers_every_enabled_madt_lapic() {
        use acpi_crate::sdt::madt::{Madt, MadtEntry};

        let binding = crate::acpi::get_acpi().find_table::<Madt>().expect("Cannot read MADT table");
        let enabled = binding
            .get()
            .entries()
            .filter(|e| match e {
                MadtEntry::LocalApic(a) => a.flags & 1 != 0,
                MadtEntry::LocalX2Apic(a) => a.flags & 1 != 0,
                _ => false,
            })
            .count();
        let map = CPU_MAP.get().expect("CPU map not initialized");
        assert!(!map.is_empty());
        assert_eq!(map.len(), enabled);
    }

    #[test_case]
    fn gs_cpu_id_is_zero_on_the_bsp() {
        assert_eq!(get_cpu_id(), 0);
        // After `per_cpu_init`, GS points at this core's `PerCPU`, not at its CPU map entry.
        // SAFETY: test binaries run `init` (which calls `per_cpu_init` on the BSP) before any test, and tests run on
        // the BSP.
        let info = unsafe { get_cpu_info() };
        assert_eq!(info.id, CpuID::new(0));
        assert_eq!(super::get_gs_base().as_u64(), info as *const PerCPU as u64);
    }
}
