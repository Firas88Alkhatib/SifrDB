use acpi_crate::{Handle, Handler, PciAddress, PhysicalMapping, aml::AmlError};
use core::ptr::NonNull;
use x86_64::{
    PhysAddr,
    instructions::port::Port,
    structures::port::{PortRead, PortWrite},
};

use crate::memory::mapping::phys_to_virt_mut;

const PCI_CONFIG_ADDRESS: u16 = 0xCF8;
const PCI_CONFIG_DATA: u16 = 0xCFC;
const PCI_CONFIG_ENABLE: u32 = 1 << 31;

// The memory/IO helpers below serve the `acpi` crate's `Handler` callbacks, which are safe by the crate's design: only
// its AML interpreter calls them, with SystemMemory/SystemIO addresses taken from firmware (operation regions). Their
// soundness therefore rests on trusting the firmware's tables, like every ACPI-based kernel. `address` is physical.

fn read_mem<T>(address: usize) -> T {
    let ptr = phys_to_virt_mut::<T>(PhysAddr::new(address as u64));
    // SAFETY: the physical-memory window maps this range (otherwise the access page-faults), and the firmware-provided
    // address names a device or memory register of type `T` (see above). MMIO is reached through the window's
    // write-back mapping and is uncached only because the firmware's MTRRs mark device ranges UC: an AML region can be
    // RAM or MMIO, so it can't simply use `vmm::map_mmio` (a UC alias of WB RAM). Drivers use `map_mmio`.
    unsafe { ptr.read_volatile() }
}
fn write_mem<T>(address: usize, value: T) {
    let ptr = phys_to_virt_mut::<T>(PhysAddr::new(address as u64));
    // SAFETY: as in `read_mem`; the firmware asked for this write.
    unsafe { ptr.write_volatile(value) }
}

fn read_io<T: PortRead>(port: u16) -> T {
    // SAFETY: the port comes from a firmware SystemIO region (see above); port I/O does not touch Rust memory.
    unsafe { Port::<T>::new(port).read() }
}
fn write_io<T: PortWrite>(port: u16, value: T) {
    // SAFETY: as in `read_io`.
    unsafe { Port::<T>::new(port).write(value) }
}

/// Reads PCI configuration space through the legacy 0xCF8/0xCFC mechanism. The address/data pair is not atomic:
/// concurrent callers on different cores can interleave (only the AML interpreter calls this today).
pub fn read_pci_config<T: PortRead>(bus: u8, device: u8, function: u8, offset: u8) -> T {
    // TODO use MCFG  if available

    // Build the address:
    // bit 31: enable (must be 1)
    // bits 23-16: bus number
    // bits 15-11: device number
    // bits 10-8: function number
    // bits 7-2: register offset (aligned to 4 bytes)
    let address: u32 = PCI_CONFIG_ENABLE
        | ((bus as u32) << 16)
        | ((device as u32) << 11)
        | ((function as u32) << 8)
        | ((offset as u32) & 0xFC);

    // SAFETY: 0xCF8/0xCFC are the PCI configuration address/data ports on x86 (q35 has them); config-space accesses do
    // not touch Rust memory.
    unsafe {
        Port::<u32>::new(PCI_CONFIG_ADDRESS).write(address);
        Port::<T>::new(PCI_CONFIG_DATA).read()
    }
}

pub fn write_pci_config<T: PortWrite>(bus: u8, device: u8, function: u8, offset: u8, value: T) {
    // Build the 32‑bit address (always a 32‑bit write).
    let address: u32 = PCI_CONFIG_ENABLE
        | ((bus as u32) << 16)
        | ((device as u32) << 11)
        | ((function as u32) << 8)
        | ((offset as u32) & 0xFC);
    // SAFETY: as in `read_pci_config`; the write was requested by firmware AML.
    unsafe {
        Port::<u32>::new(PCI_CONFIG_ADDRESS).write(address);
        Port::<T>::new(PCI_CONFIG_DATA).write(value);
    }
}

#[derive(Clone, Copy)]
pub struct AcpiHandler;

impl Handler for AcpiHandler {
    unsafe fn map_physical_region<T>(&self, physical_address: usize, size: usize) -> PhysicalMapping<Self, T> {
        let phys = PhysAddr::new(physical_address as u64);
        let virt = phys_to_virt_mut::<T>(phys);
        PhysicalMapping {
            physical_start: physical_address,
            virtual_start: NonNull::new(virt).expect("Failed to map physical region in AcpiHandler"),
            region_length: size,
            mapped_length: size,
            handler: *self,
        }
    }

    fn unmap_physical_region<T>(_region: &PhysicalMapping<Self, T>) {}

    fn read_u8(&self, address: usize) -> u8 {
        read_mem(address)
    }

    fn read_u16(&self, address: usize) -> u16 {
        read_mem(address)
    }

    fn read_u32(&self, address: usize) -> u32 {
        read_mem(address)
    }

    fn read_u64(&self, address: usize) -> u64 {
        read_mem(address)
    }

    fn write_u8(&self, address: usize, value: u8) {
        write_mem(address, value);
    }

    fn write_u16(&self, address: usize, value: u16) {
        write_mem(address, value);
    }

    fn write_u32(&self, address: usize, value: u32) {
        write_mem(address, value);
    }

    fn write_u64(&self, address: usize, value: u64) {
        write_mem(address, value);
    }

    fn read_io_u8(&self, port: u16) -> u8 {
        read_io(port)
    }

    fn read_io_u16(&self, port: u16) -> u16 {
        read_io(port)
    }

    fn read_io_u32(&self, port: u16) -> u32 {
        read_io(port)
    }

    fn write_io_u8(&self, port: u16, value: u8) {
        write_io(port, value);
    }

    fn write_io_u16(&self, port: u16, value: u16) {
        write_io(port, value);
    }

    fn write_io_u32(&self, port: u16, value: u32) {
        write_io(port, value);
    }

    fn read_pci_u8(&self, address: PciAddress, offset: u16) -> u8 {
        read_pci_config(address.bus(), address.device(), address.function(), offset as u8)
    }

    fn read_pci_u16(&self, address: PciAddress, offset: u16) -> u16 {
        read_pci_config(address.bus(), address.device(), address.function(), offset as u8)
    }

    fn read_pci_u32(&self, address: PciAddress, offset: u16) -> u32 {
        read_pci_config(address.bus(), address.device(), address.function(), offset as u8)
    }

    fn write_pci_u8(&self, address: PciAddress, offset: u16, value: u8) {
        write_pci_config(address.bus(), address.device(), address.function(), offset as u8, value)
    }

    fn write_pci_u16(&self, address: PciAddress, offset: u16, value: u16) {
        write_pci_config(address.bus(), address.device(), address.function(), offset as u8, value)
    }

    fn write_pci_u32(&self, address: PciAddress, offset: u16, value: u32) {
        write_pci_config(address.bus(), address.device(), address.function(), offset as u8, value)
    }

    fn nanos_since_boot(&self) -> u64 {
        todo!()
    }

    fn stall(&self, _microseconds: u64) {
        todo!()
    }

    fn sleep(&self, milliseconds: u64) {
        // TODO better approach when we have the scheduler done
        self.stall(milliseconds * 1000);
    }

    fn create_mutex(&self) -> Handle {
        todo!()
    }

    fn acquire(&self, _mutex: Handle, _timeout: u16) -> Result<(), AmlError> {
        todo!()
    }

    fn release(&self, _mutex: Handle) {
        todo!()
    }
}
