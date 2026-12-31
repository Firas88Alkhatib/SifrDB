use acpi_crate::{
    AcpiTables,
    sdt::{
        fadt::Fadt,
        madt::{Madt, MadtEntry},
    },
};
use bootloader_api::BootInfo;
use spin::Once;

pub use timeconv::rtc::CmosRtc;

mod acpi_handler;
use acpi_handler::AcpiHandler;

static ACPI_TABLES: Once<AcpiTables<AcpiHandler>> = Once::new();

pub fn init(boot_info: &BootInfo) -> Result<(), &'static str> {
    let rsdp_address = boot_info.rsdp_addr.into_option().ok_or("Failed to get RSDP address")?;

    // SAFETY: the bootloader passes the firmware's RSDP address, and `AcpiHandler` maps any physical range through the
    // physical-memory window that `memory::init_mapping` set up before this call.
    let acpi_table = unsafe { AcpiTables::from_rsdp(AcpiHandler, rsdp_address as usize) }
        .map_err(|_| "Failed to parse ACPI tables")?;

    ACPI_TABLES.call_once(|| acpi_table);
    Ok(())
}

pub fn get_acpi() -> &'static AcpiTables<AcpiHandler> {
    ACPI_TABLES.get().expect("ACPI tables not initialized")
}

pub fn get_cpu_count() -> Result<usize, &'static str> {
    let mut count = 0;
    for_each_lapic_id(|_| count += 1)?;
    Ok(count)
}

/// Calls `f` with the APIC ID of every enabled processor in the MADT, in MADT order.
pub fn for_each_lapic_id(mut f: impl FnMut(u32)) -> Result<(), &'static str> {
    let binding = get_acpi().find_table::<Madt>().ok_or("Cannot read MADT table")?;
    let madt = binding.get();

    for entry in madt.entries() {
        match entry {
            MadtEntry::LocalApic(apic) if is_lapic_enabled(apic.flags) => f(apic.apic_id as u32),
            MadtEntry::LocalX2Apic(apic) if is_lapic_enabled(apic.flags) => f(apic.x2apic_id),
            _ => {}
        }
    }
    Ok(())
}
pub fn is_lapic_enabled(flags: u32) -> bool {
    (flags & 0x01) != 0
}

/// The FADT's view of the CMOS RTC (the decision is `timeconv::rtc::CmosRtc::from_fadt`). Without a FADT: present,
/// no century register (the PC default).
pub fn cmos_rtc() -> CmosRtc {
    let Some(mapping) = get_acpi().find_table::<Fadt>() else {
        return CmosRtc::DEFAULT;
    };
    let fadt = mapping.get();
    // Both fields are in a packed struct: copy them out before use.
    let (century, boot_arch) = (fadt.century, fadt.iapc_boot_arch);
    // `IAPC_BOOT_ARCH` bit 5, "CMOS RTC Not Present" (the crate names it after what the firmware offers instead).
    CmosRtc::from_fadt(boot_arch.use_time_and_alarm_namespace_for_rtc(), century)
}
