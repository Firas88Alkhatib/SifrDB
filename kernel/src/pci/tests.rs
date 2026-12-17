//! In-QEMU PCI tests. xtask gives every VM an NVMe controller (`-device nvme`) and a modern-only virtio-net device
//! (`virtio-net-pci,disable-legacy=on`) besides q35's own functions.

use alloc::vec::Vec;

use acpi_crate::sdt::mcfg::Mcfg;
use pci_crate::{BarKind, Bdf, ConfigSpace, EcamRegion, MsixCap, reg, virtio_cfg};
use x86_64::{PhysAddr, VirtAddr};

use super::{BarError, Device, devices, find};
use crate::{memory::vmm, time};

const NVME: (u16, u16) = (0x1B36, 0x0010);
const VIRTIO_NET_MODERN: (u16, u16) = (0x1AF4, 0x1041);
const Q35_HOST_BRIDGE: (u16, u16) = (0x8086, 0x29C0);
const PCIE_ROOT_PORT: (u16, u16) = (0x1B36, 0x000C);

fn only(ids: (u16, u16)) -> &'static Device {
    let mut it = find(ids.0, ids.1);
    let d = it.next().unwrap_or_else(|| panic!("no {:04x}:{:04x} device", ids.0, ids.1));
    assert!(it.next().is_none(), "two {:04x}:{:04x} devices", ids.0, ids.1);
    d
}

/// The MCFG's regions, read straight from ACPI (not through `init`).
fn mcfg_regions() -> Vec<EcamRegion> {
    let mcfg = crate::acpi::get_acpi().find_table::<Mcfg>().expect("no MCFG");
    mcfg.get()
        .entries()
        .iter()
        .map(|e| {
            let (base, seg, start, end) = (e.base_address, e.pci_segment_group, e.bus_number_start, e.bus_number_end);
            EcamRegion::new(base, seg, start, end).expect("bad MCFG entry")
        })
        .collect()
}

#[test_case]
fn host_bridge_is_found_at_00_00_0() {
    let d = devices().iter().find(|d| d.bdf() == Bdf::new(0, 0, 0).unwrap()).expect("nothing at 00:00.0");
    assert_eq!(d.segment(), 0);
    assert_eq!((d.vendor_id(), d.device_id()), Q35_HOST_BRIDGE);
    assert_eq!((d.class().0, d.class().1), (0x06, 0x00));
}

#[test_case]
fn every_function_appears_once() {
    let all = devices();
    assert!(all.len() >= 4, "only {} functions", all.len());
    for (i, d) in all.iter().enumerate() {
        assert!(d.vendor_id() != 0xFFFF);
        assert!(all[..i].iter().all(|e| (e.segment(), e.bdf()) != (d.segment(), d.bdf())), "{} listed twice", d.bdf());
    }
}

#[test_case]
fn nvme_is_found_with_exact_ids_and_a_64_bit_bar0() {
    let d = only(NVME);
    assert_eq!(d.class(), (0x01, 0x08, 0x02), "mass storage / NVM / NVMe");
    assert_eq!(d.info().header.header_type, 0);
    let bar0 = d.bar(0).expect("no BAR0");
    assert_eq!(bar0.kind, BarKind::Mem64);
    assert!(bar0.size.is_power_of_two() && bar0.size >= 0x2000, "BAR0 size {:#x}", bar0.size);
    assert_eq!(bar0.address % bar0.size, 0, "BAR0 not naturally aligned");
    assert!(d.bar(1).is_none(), "BAR1 is BAR0's high half");
}

#[test_case]
fn nvme_registers_read_through_the_uncached_bar() {
    let d = only(NVME);
    let bar = d.map_bar(0).expect("map_bar failed");
    assert_eq!(bar.len(), d.bar(0).unwrap().size);
    assert_eq!(bar.phys().as_u64(), d.bar(0).unwrap().address);
    vmm::assert_uncached_mmio(VirtAddr::from_ptr(bar.virt()), bar.len());
    assert!(core::ptr::eq(bar, d.map_bar(0).expect("second map_bar failed")), "BAR mapped twice");

    d.enable_memory();
    let cap = bar.read_u64(0);
    let (mqes, timeout, dstrd, css) = (cap & 0xFFFF, (cap >> 24) & 0xFF, (cap >> 32) & 0xF, (cap >> 37) & 0xFF);
    assert_ne!(cap, u64::MAX, "CAP reads all ones: decode off or wrong mapping");
    assert!(mqes >= 1, "CAP.MQES {mqes}");
    assert!(timeout >= 1, "CAP.TO {timeout}");
    assert!(dstrd <= 8, "CAP.DSTRD {dstrd}");
    assert!(css & 1 != 0, "CAP.CSS lacks the NVM command set: {cap:#x}");
    // Two 32-bit reads give the same value as the 64-bit one.
    assert_eq!(u64::from(bar.read_u32(0)) | u64::from(bar.read_u32(4)) << 32, cap);
    let vs = bar.read_u32(8);
    assert_eq!(vs >> 16, 1, "NVMe VS {vs:#x} is not 1.x");
    crate::s_println!("NVMe CAP {cap:#x} VS {}.{}.{}", vs >> 16, (vs >> 8) & 0xFF, vs & 0xFF);
}

#[test_case]
fn virtio_net_has_its_structures_inside_its_bars() {
    let d = only(VIRTIO_NET_MODERN);
    assert_eq!(d.class(), (0x02, 0x00, 0x00), "network / ethernet");
    let caps = &d.info().virtio;
    for ty in [virtio_cfg::COMMON, virtio_cfg::NOTIFY, virtio_cfg::ISR, virtio_cfg::DEVICE] {
        let cap = caps.find(ty).unwrap_or_else(|| panic!("no virtio capability of type {ty}"));
        let bar = d.bar(usize::from(cap.bar)).unwrap_or_else(|| panic!("type {ty}: BAR{} not implemented", cap.bar));
        assert!(bar.is_memory(), "type {ty}: BAR{} is I/O", cap.bar);
        assert!(cap.length > 0, "type {ty}: empty structure");
        assert!(bar.contains(u64::from(cap.offset), u64::from(cap.length)), "type {ty}: {cap:?} outside {bar:?}");
    }
    let notify = caps.find(virtio_cfg::NOTIFY).unwrap();
    assert!(notify.notify_off_multiplier.is_power_of_two() || notify.notify_off_multiplier == 0);
    assert_eq!(caps.dropped, 0);
}

#[test_case]
fn virtio_net_common_config_is_readable() {
    let d = only(VIRTIO_NET_MODERN);
    let common = *d.info().virtio.find(virtio_cfg::COMMON).expect("no common config");
    let bar = d.map_bar(usize::from(common.bar)).expect("map_bar failed");
    vmm::assert_uncached_mmio(VirtAddr::from_ptr(bar.virt()), bar.len());
    d.enable_memory();
    let base = u64::from(common.offset);
    // struct virtio_pci_common_cfg: device_feature_select @0, device_feature @4, num_queues @0x12.
    let num_queues = bar.read_u16(base + 0x12);
    assert!(num_queues >= 2, "num_queues {num_queues}");
    bar.write_u32(base, 1);
    let features_hi = bar.read_u32(base + 4);
    bar.write_u32(base, 0);
    assert!(features_hi & 1 != 0, "VIRTIO_F_VERSION_1 (feature 32) not offered: {features_hi:#x}");
    crate::s_println!("virtio-net num_queues {num_queues}");
}

/// Table and pending-bit array of `msix` lie inside one of `d`'s memory BARs.
fn assert_msix_inside_bars(d: &Device, msix: &MsixCap) {
    for (what, bir, offset, len) in [
        ("table", msix.table_bir, msix.table_offset, msix.table_bytes()),
        ("PBA", msix.pba_bir, msix.pba_offset, msix.pba_bytes()),
    ] {
        let bar = d.bar(usize::from(bir)).unwrap_or_else(|| panic!("{}: MSI-X {what} in missing BAR{bir}", d.bdf()));
        assert!(bar.is_memory(), "{}: MSI-X {what} in an I/O BAR", d.bdf());
        assert!(bar.contains(u64::from(offset), len), "{}: MSI-X {what} {offset:#x}+{len:#x} outside {bar:?}", d.bdf());
    }
}

#[test_case]
fn nvme_and_virtio_net_have_msix_inside_a_bar() {
    for ids in [NVME, VIRTIO_NET_MODERN] {
        let d = only(ids);
        let msix = d.info().msix.unwrap_or_else(|| panic!("{:04x}:{:04x} has no MSI-X", ids.0, ids.1));
        assert!(msix.table_size >= 1);
        assert_msix_inside_bars(d, &msix);
    }
    for d in devices() {
        if let Some(msix) = &d.info().msix {
            assert_msix_inside_bars(d, msix);
        }
    }
}

#[test_case]
fn bars_are_aligned_and_do_not_overlap() {
    let mut ranges: Vec<(BarKind, u64, u64, Bdf, usize)> = Vec::new();
    for d in devices() {
        for (i, bar) in d.info().bars.iter() {
            if bar.address == 0 {
                continue;
            }
            assert_eq!(bar.address % bar.size, 0, "{} BAR{i} {bar:?} not naturally aligned", d.bdf());
            let end = bar.end().unwrap_or_else(|| panic!("{} BAR{i} wraps", d.bdf()));
            ranges.push((bar.kind, bar.address, end, d.bdf(), i));
        }
    }
    let memory_bars = ranges.iter().filter(|r| r.0 != BarKind::Io).count();
    assert!(memory_bars >= 3, "only {memory_bars} assigned memory BARs: vacuous");
    for (i, a) in ranges.iter().enumerate() {
        for b in &ranges[..i] {
            let same_space = (a.0 == BarKind::Io) == (b.0 == BarKind::Io);
            assert!(
                !same_space || a.2 <= b.1 || b.2 <= a.1,
                "{} BAR{} {:#x}..{:#x} overlaps {} BAR{} {:#x}..{:#x}",
                a.3,
                a.4,
                a.1,
                a.2,
                b.3,
                b.4,
                b.1,
                b.2
            );
        }
    }
}

/// Probing again (sizing every BAR a second time) gives the same result and leaves the command register and every BAR
/// register as it was: the sizing restores what it changes.
#[test_case]
fn probing_restores_command_and_bars() {
    for d in devices() {
        // SAFETY: probing writes only the command and BAR registers and restores them (that is what this test checks);
        // tests run on the BSP while the APs idle, and no BAR of these devices is moved while mapped: each register
        // gets its original value back before anything else runs.
        let cfg = unsafe { d.config_raw() };
        let count = d.info().header.bar_count() as u16;
        let command = cfg.read_u16(reg::COMMAND);
        let raw: Vec<u32> = (0..count).map(|i| cfg.read_u32(reg::BAR0 + 4 * i)).collect();
        let again = pci_crate::probe(cfg, d.bdf()).expect("function vanished");
        assert_eq!(cfg.read_u16(reg::COMMAND), command, "{}: command register changed", d.bdf());
        let after: Vec<u32> = (0..count).map(|i| cfg.read_u32(reg::BAR0 + 4 * i)).collect();
        assert_eq!(after, raw, "{}: BAR registers changed", d.bdf());
        assert_eq!(again.bars, d.info().bars, "{}: BARs size differently", d.bdf());
        assert_eq!(again.msix, d.info().msix);
        assert_eq!(again.virtio, d.info().virtio);
    }
}

/// Every function's command and BAR registers, read once right after `init` and before any test runs (the lib's test
/// entry point calls `snapshot_after_init`), so the checks against them do not depend on which tests ran first.
struct BootSnapshot {
    command: u16,
    bars: [u32; 6],
}

static AFTER_INIT: spin::Once<Vec<BootSnapshot>> = spin::Once::new();

/// Records every function's command and BAR registers as `init` left them. Called by the test entry point between
/// `init` and the first test.
pub(crate) fn snapshot_after_init() {
    AFTER_INIT.call_once(|| {
        devices()
            .iter()
            .map(|d| {
                let cfg = d.config();
                let mut bars = [0; 6];
                for (i, b) in bars.iter_mut().enumerate().take(d.info().header.bar_count()) {
                    *b = cfg.read_u32(reg::BAR0 + 4 * i as u16);
                }
                BootSnapshot { command: cfg.read_u16(reg::COMMAND), bars }
            })
            .collect()
    });
}

/// `init`'s probe left every function's command register as the firmware set it (decode was turned off while sizing
/// and restored; the NVMe controller is left running for its I/O queues: decode and bus mastering on), and every BAR
/// register holding the address the firmware assigned. Compared against the snapshot taken before any test ran, so NVMe and virtio-net are checked too even
/// though other tests enable their decode.
#[test_case]
fn enumeration_left_command_and_bar_registers_unchanged() {
    let after = AFTER_INIT.get().expect("the test entry point did not call snapshot_after_init");
    assert_eq!(after.len(), devices().len());
    let mut decode_on = 0;
    let mut bars_checked = 0;
    for (d, snap) in devices().iter().zip(after) {
        // The NVMe boot probe (`drivers::nvme::probe_at_boot`, inside `init`) leaves its controller running with an
        // I/O queue pair per core: decode and bus mastering on, whatever the firmware left; every other bit must be
        // as found. (Stopping it restores decode: `nvme_boot_probe_kept_a_queue_per_core_and_stops_cleanly`.)
        let nvme = d.class() == crate::drivers::nvme::NVME_CLASS;
        let probed = if nvme { pci_crate::command::BUS_MASTER | pci_crate::command::MEMORY_SPACE } else { 0 };
        assert_eq!(snap.command & probed, probed, "{}: the NVMe controller is not running after boot", d.bdf());
        assert_eq!(
            snap.command | probed,
            d.command_at_boot() | probed,
            "{}: init changed the command register",
            d.bdf()
        );
        if d.command_at_boot() & pci_crate::command::MEMORY_SPACE != 0 {
            decode_on += 1;
        }
        for (i, bar) in d.info().bars.iter() {
            let low = snap.bars[i];
            let flags = if bar.kind == BarKind::Io { 0x3 } else { 0xF };
            let mut address = u64::from(low & !flags);
            if bar.kind == BarKind::Mem64 {
                address |= u64::from(snap.bars[i + 1]) << 32;
            }
            assert_eq!(address, bar.address, "{} BAR{i}: register {low:#x} after init, assigned {bar:?}", d.bdf());
            bars_checked += 1;
        }
    }
    for ids in [NVME, VIRTIO_NET_MODERN] {
        let d = only(ids);
        assert!(d.command_at_boot() & pci_crate::command::MEMORY_SPACE != 0, "{}: firmware left decode off", d.bdf());
    }
    assert!(decode_on >= 2 && bars_checked >= 4, "vacuous: {decode_on} functions decoding, {bars_checked} BARs");
}

/// An independent brute-force scan through raw ECAM reads (no `crates/pci` enumeration logic): every function whose
/// vendor ID answers, on every bus of every MCFG region, functions 1..8 only next to a present function 0. Must equal
/// the boot table. Also checks the multifunction rule on QEMU's topology: q35's ICH9 at 00:1f is multifunction (1f.0
/// LPC, 1f.2 SATA, 1f.3 SMBus), the NVMe controller is not.
#[test_case]
fn raw_ecam_scan_matches_the_table_and_multifunction_rule() {
    let mut raw: Vec<(u16, Bdf)> = Vec::new();
    for r in &mcfg_regions() {
        let virt = vmm::map_mmio(PhysAddr::new(r.window_start()), r.size()).expect("map_mmio failed").as_u64();
        for bus in r.bus_start..=r.bus_end {
            for dev in 0..32u8 {
                for func in 0..8u8 {
                    let offset = u64::from(bus - r.bus_start) << 20 | u64::from(dev) << 15 | u64::from(func) << 12;
                    let cfg = super::EcamFunction { base: (virt + offset) as *mut u8 };
                    if cfg.read_u16(reg::VENDOR_ID) == 0xFFFF {
                        if func == 0 {
                            break;
                        }
                        continue;
                    }
                    raw.push((r.segment, Bdf::new(bus, dev, func).unwrap()));
                }
            }
        }
    }
    let mut table: Vec<(u16, Bdf)> = devices().iter().map(|d| (d.segment(), d.bdf())).collect();
    table.sort_unstable();
    raw.sort_unstable();
    assert_eq!(table, raw, "the boot table differs from a raw scan");

    let at = |bus, dev, func| devices().iter().find(|d| d.bdf() == Bdf::new(bus, dev, func).unwrap());
    let lpc = at(0, 0x1F, 0).expect("no 00:1f.0");
    assert!(lpc.info().header.multifunction, "00:1f.0 is not multifunction");
    assert!(at(0, 0x1F, 2).is_some() && at(0, 0x1F, 3).is_some(), "00:1f.2 / 00:1f.3 missing");
    assert!(!only(NVME).info().header.multifunction);
    for d in devices().iter().filter(|d| d.bdf().function != 0) {
        let f0 = at(d.bdf().bus, d.bdf().device, 0).unwrap_or_else(|| panic!("{} without function 0", d.bdf()));
        assert!(f0.info().header.multifunction, "{} listed but function 0 is single-function", d.bdf());
    }
}

/// ECAM addressing of a region whose start bus is not 0, on real hardware: MCFG's `base` is the address of bus 0, so a
/// region `base, buses 1..=1` covers QEMU's real bus 1 (behind the root port, where the NVMe sits) and its window
/// starts 1 MiB above `base`. Walking it from bus 1 must find exactly the real bus 1's functions under their real bus
/// number. (The `acpi` crate's formula, `base + ((bus − start) << 20)`, would read bus 0 here instead.)
#[test_case]
fn region_with_a_non_zero_start_bus_uses_absolute_bus_numbers() {
    let real = *mcfg_regions().first().expect("no MCFG region");
    assert_eq!(real.bus_start, 0, "QEMU's MCFG starts at bus 0; this test assumes it");
    let nvme = only(NVME).bdf();
    assert_eq!(nvme.bus, 1, "the NVMe is expected on bus 1, behind the root port");
    let region = EcamRegion::new(real.base, real.segment, 1, 1).unwrap();
    assert_eq!(region.window_start(), real.base + (1 << 20));
    let virt = vmm::map_mmio(PhysAddr::new(region.window_start()), region.size()).expect("map_mmio failed").as_u64();
    let ecam = super::Ecam { region, virt };
    let cfg = pci_crate::ConfigAccess::function(&ecam, nvme).expect("bus 1 is inside");
    assert_eq!(cfg.base as u64, virt + (u64::from(nvme.device) << 15 | u64::from(nvme.function) << 12));
    assert_eq!((cfg.read_u16(reg::VENDOR_ID), cfg.read_u16(reg::DEVICE_ID)), NVME);
    assert!(pci_crate::ConfigAccess::function(&ecam, Bdf::new(0, 0, 0).unwrap()).is_none(), "bus 0 is outside");

    let mut found: Vec<Bdf> = Vec::new();
    let buses = pci_crate::walk(&ecam, 1, |bdf, cfg| {
        assert_ne!(cfg.read_u16(reg::VENDOR_ID), Q35_HOST_BRIDGE.0, "{bdf}: read bus 0's host bridge");
        found.push(bdf);
    });
    assert_eq!(buses, 1);
    let mut bus1: Vec<Bdf> = devices().iter().filter(|d| d.bdf().bus == 1).map(|d| d.bdf()).collect();
    found.sort_unstable();
    bus1.sort_unstable();
    assert!(!bus1.is_empty(), "vacuous");
    assert_eq!(found, bus1);
    assert_eq!(pci_crate::walk(&ecam, 0, |bdf, _| panic!("found {bdf} outside the region")), 0);
}

/// QEMU's topology crosses a bridge: the NVMe sits behind a PCIe root port (1b36:000c) on bus 0, on that port's
/// secondary bus, and the boot-time walk scanned at least that second bus.
#[test_case]
fn nvme_sits_behind_the_root_port() {
    let nvme = only(NVME).bdf();
    assert!(nvme.bus >= 1, "NVMe on bus {}", nvme.bus);
    let port = only(PCIE_ROOT_PORT);
    assert_eq!(port.bdf().bus, 0);
    assert_eq!(port.class(), (0x06, 0x04, 0x00), "PCI-to-PCI bridge");
    assert_eq!(port.info().header.header_type, pci_crate::header_type::PCI_BRIDGE);
    let buses = port.info().bridge.expect("root port without bus numbers");
    assert_eq!(buses.secondary, nvme.bus);
    assert!(buses.subordinate >= buses.secondary);
    let regions = mcfg_regions();
    let r = regions.iter().find(|r| r.contains_bus(0)).expect("no region with bus 0");
    let ecam = super::Ecam {
        region: *r,
        virt: vmm::map_mmio(PhysAddr::new(r.window_start()), r.size()).expect("map_mmio failed").as_u64(),
    };
    assert!(pci_crate::walk(&ecam, r.bus_start, |_, _| {}) >= 2, "the walk did not cross the root port");
}

/// `Mmio::reg` checks bounds and alignment once; its handle reads and writes the same registers as the checked
/// accessors.
#[test_case]
fn mmio_reg_handles_are_checked_once_and_access_the_register() {
    let d = only(VIRTIO_NET_MODERN);
    let common = *d.info().virtio.find(virtio_cfg::COMMON).expect("no common config");
    let bar = d.map_bar(usize::from(common.bar)).expect("map_bar failed");
    d.enable_memory();
    let len = bar.len();
    assert!(bar.reg::<u8>(len - 1).is_some() && bar.reg::<u64>(len - 8).is_some());
    assert!(bar.reg::<u8>(len).is_none(), "one past the end");
    assert!(bar.reg::<u32>(len - 2).is_none(), "straddles the end");
    assert!(bar.reg::<u32>(2).is_none() && bar.reg::<u16>(1).is_none() && bar.reg::<u64>(4).is_none(), "unaligned");
    assert!(bar.reg::<u64>(u64::MAX - 3).is_none(), "overflow");

    let base = u64::from(common.offset);
    let select = bar.reg::<u32>(base).expect("device_feature_select");
    let feature = bar.reg::<u32>(base + 4).expect("device_feature");
    let num_queues = bar.reg::<u16>(base + 0x12).expect("num_queues");
    assert_eq!(select.addr() as u64, bar.virt() as u64 + base);
    assert_eq!(num_queues.read(), bar.read_u16(base + 0x12));
    select.write(1);
    assert_eq!(bar.read_u32(base), 1, "the handle's write did not reach the register");
    assert!(feature.read() & 1 != 0, "VIRTIO_F_VERSION_1 not seen through the handle");
    let copy = select;
    copy.write(0);
    assert_eq!(select.read(), 0);
}

/// `Mmio` accepts every naturally aligned access that ends at the BAR's last byte (the bounds check is not off by
/// one the strict way). The out-of-range and unaligned panics are `kernel/tests/mmio_{out_of_bounds,unaligned}.rs`.
#[test_case]
fn mmio_accepts_accesses_up_to_the_last_byte() {
    let d = only(VIRTIO_NET_MODERN);
    let notify = *d.info().virtio.find(virtio_cfg::NOTIFY).expect("no notify capability");
    let bar = d.map_bar(usize::from(notify.bar)).expect("map_bar failed");
    let len = bar.len();
    assert!(!bar.is_empty() && len >= 0x1000);
    d.enable_memory();
    // QEMU's notify region reads as 0; the reads must not panic (and the last register is in the notify structure).
    assert!(u64::from(notify.offset) + u64::from(notify.length) == len, "notify structure does not end the BAR");
    let _ = bar.read_u32(len - 4);
    let _ = bar.read_u16(len - 2);
    let _ = bar.read_u8(len - 1);
}

/// A BAR mapped on the BSP reads the same on every AP (the mapping lives in the shared kernel level-4 entry).
#[test_case]
fn nvme_cap_reads_the_same_on_every_core() {
    fn read_cap(virt: usize) -> u64 {
        // SAFETY: `virt` is NVMe BAR0 as mapped by `map_bar` (UC, kernel lifetime), CAP is a read-only 64-bit register
        // at offset 0 and reading it has no side effect.
        unsafe { (virt as *const u64).read_volatile() }
    }
    let d = only(NVME);
    let bar = d.map_bar(0).expect("map_bar failed");
    d.enable_memory();
    let cap = bar.read_u64(0);
    assert_ne!(cap, u64::MAX);
    let mut cores = 0;
    crate::cpu::smp::call::run_on_all(read_cap, bar.virt() as usize, |cpu, value| {
        assert_eq!(value, cap, "CPU {cpu} reads NVMe CAP {value:#x}, BSP {cap:#x}");
        cores += 1;
    })
    .expect("run_on_all failed");
    assert!(cores >= 2, "no APs: the test is vacuous");
}

#[test_case]
fn map_bar_rejects_what_it_cannot_map() {
    let nvme = only(NVME);
    assert_eq!(nvme.map_bar(1).err(), Some(BarError::NoSuchBar), "high half of a 64-bit BAR");
    assert_eq!(nvme.map_bar(6).err(), Some(BarError::NoSuchBar));
    if let Some((d, i)) =
        devices().iter().find_map(|d| d.info().bars.iter().find(|(_, b)| b.kind == BarKind::Io).map(|(i, _)| (d, i)))
    {
        assert_eq!(d.map_bar(i).err(), Some(BarError::NotMemory));
    }
}

#[test_case]
fn ecam_regions_are_mapped_uncached_and_hold_every_function() {
    let regions = mcfg_regions();
    assert!(!regions.is_empty());
    for r in &regions {
        // `map_mmio` returns the mapping `init` made (it is idempotent).
        let virt = vmm::map_mmio(PhysAddr::new(r.window_start()), r.size()).expect("map_mmio failed");
        vmm::assert_uncached_mmio(virt, r.size());
        for d in devices().iter().filter(|d| d.segment() == r.segment && r.contains_bus(d.bdf().bus)) {
            let offset = r.window_offset(d.bdf()).unwrap();
            assert_eq!(r.function_address(d.bdf()), Some(r.window_start() + offset));
            assert_eq!(
                d.config().base() as u64,
                virt.as_u64() + offset,
                "{}: config space not in the ECAM map",
                d.bdf()
            );
        }
    }
    for d in devices() {
        assert!(
            regions.iter().any(|r| r.segment == d.segment() && r.contains_bus(d.bdf().bus)),
            "{} is outside every MCFG region",
            d.bdf()
        );
    }
}

/// The bridge walk finds exactly what a brute-force scan of every bus in the MCFG range finds (QEMU's firmware programs
/// every bridge). Logs both costs, which is why `init` walks.
#[test_case]
fn bridge_walk_matches_a_full_bus_scan() {
    let regions = mcfg_regions();
    let mut scanned: Vec<(u16, Bdf)> = Vec::new();
    let start = time::now();
    for r in &regions {
        let virt = vmm::map_mmio(PhysAddr::new(r.window_start()), r.size()).expect("map_mmio failed").as_u64();
        let ecam = super::Ecam { region: *r, virt };
        pci_crate::scan_buses(&ecam, r.bus_start..=r.bus_end, |bdf, _| scanned.push((r.segment, bdf)));
    }
    let scan_time = time::now() - start;
    let start = time::now();
    let mut walked: Vec<(u16, Bdf)> = Vec::new();
    for r in &regions {
        let virt = vmm::map_mmio(PhysAddr::new(r.window_start()), r.size()).expect("map_mmio failed").as_u64();
        let ecam = super::Ecam { region: *r, virt };
        pci_crate::walk(&ecam, r.bus_start, |bdf, _| walked.push((r.segment, bdf)));
    }
    let walk_time = time::now() - start;
    let mut table: Vec<(u16, Bdf)> = devices().iter().map(|d| (d.segment(), d.bdf())).collect();
    scanned.sort_unstable();
    walked.sort_unstable();
    table.sort_unstable();
    assert_eq!(walked, table, "the walk differs from the boot table");
    assert_eq!(scanned, table, "a full scan finds functions the walk missed");
    crate::s_println!(
        "pci: full scan {} us, bridge walk {} us ({} functions)",
        scan_time.as_micros(),
        walk_time.as_micros(),
        table.len()
    );
}
