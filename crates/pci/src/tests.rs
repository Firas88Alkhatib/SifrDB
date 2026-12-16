use std::collections::BTreeSet;

use proptest::prelude::*;

use crate::{
    Bar, BarKind, Bdf, BridgeBuses, Capabilities, ConfigSpace, EcamRegion, Enumerated, Header, MAX_VIRTIO_CAPS,
    McfgAllocation, McfgError, MsixCap, TableFull, VirtioCap, cap_id, command, decode_bar, ecam_regions,
    fake::{FakeBar, FakeBus, FakeFunction},
    header_type, probe, probe_all, reg, scan_buses, size_bars, virtio_cfg, walk,
};

// ---- addresses ----

#[test]
fn bdf_validates_and_prints_like_lspci() {
    assert_eq!(Bdf::new(0, 31, 7), Some(Bdf { bus: 0, device: 31, function: 7 }));
    assert_eq!(Bdf::new(0, 32, 0), None);
    assert_eq!(Bdf::new(0, 0, 8), None);
    assert_eq!(Bdf::new(0xAB, 0x1F, 3).unwrap().to_string(), "ab:1f.3");
    assert_eq!(Bdf::new(0, 4, 0).unwrap().to_string(), "00:04.0");
}

#[test]
fn ecam_offsets_follow_the_pcie_layout() {
    let q35 = EcamRegion::new(0xB000_0000, 0, 0, 255).unwrap();
    assert_eq!(q35.size(), 256 << 20);
    assert_eq!(q35.window_start(), 0xB000_0000);
    assert_eq!(q35.function_address(Bdf::new(0, 0, 0).unwrap()), Some(0xB000_0000));
    assert_eq!(q35.function_address(Bdf::new(0, 0, 1).unwrap()), Some(0xB000_0000 + (1 << 12)));
    assert_eq!(q35.function_address(Bdf::new(0, 1, 0).unwrap()), Some(0xB000_0000 + (1 << 15)));
    assert_eq!(q35.function_address(Bdf::new(1, 0, 0).unwrap()), Some(0xB000_0000 + (1 << 20)));
    assert_eq!(q35.window_offset(Bdf::new(255, 31, 7).unwrap()), Some((256 << 20) - 4096));

    // A region of buses 0x10..=0x1F: `base` is still the address of bus 0 (Linux, FreeBSD; the `acpi` crate gets this
    // wrong), so bus 0x10 is at base + 16 MiB; the window starts there and is indexed relative to it.
    let r = EcamRegion::new(0xE000_0000, 1, 0x10, 0x1F).unwrap();
    assert_eq!(r.size(), 16 << 20);
    assert_eq!(r.window_start(), 0xE000_0000 + (0x10 << 20));
    assert_eq!(r.function_address(Bdf::new(0x10, 0, 0).unwrap()), Some(0xE100_0000));
    assert_eq!(r.window_offset(Bdf::new(0x10, 0, 0).unwrap()), Some(0));
    assert_eq!(r.function_address(Bdf::new(0x12, 3, 5).unwrap()), Some(0xE000_0000 + (0x12 << 20 | 3 << 15 | 5 << 12)));
    assert_eq!(r.window_offset(Bdf::new(0x12, 3, 5).unwrap()), Some(2 << 20 | 3 << 15 | 5 << 12));
    assert_eq!(r.function_address(Bdf::new(0x0F, 0, 0).unwrap()), None);
    assert_eq!(r.function_address(Bdf::new(0x20, 0, 0).unwrap()), None);
    assert!(r.contains_bus(0x1F) && !r.contains_bus(0x20));

    assert_eq!(EcamRegion::new(0, 0, 5, 4), None);
    assert_eq!(EcamRegion::new(0, 0, 7, 7).unwrap().size(), 1 << 20);
    assert_eq!(EcamRegion::new(0x800, 0, 0, 0), None, "base not 4 KiB aligned");
    assert_eq!(EcamRegion::new((1 << 52) - (1 << 20), 0, 0, 1), None, "window past 2^52");
    assert!(EcamRegion::new((1 << 52) - (2 << 20), 0, 0, 1).is_some(), "window ending exactly at 2^52");
    assert_eq!(EcamRegion::new(!0xFFFu64, 0, 0, 255), None, "overflow");
}

fn alloc(base: u64, segment: u16, bus_start: u8, bus_end: u8) -> McfgAllocation {
    McfgAllocation { base, segment, bus_start, bus_end }
}

#[test]
fn mcfg_allocations_become_regions() {
    let mut out = [None; 4];
    let entries =
        [alloc(0xB000_0000, 0, 0, 0x7F), alloc(0xB000_0000, 0, 0x80, 0xFF), alloc(0xC000_0000, 1, 0x20, 0x2F)];
    assert_eq!(ecam_regions(entries, &mut out), Ok(3));
    assert_eq!(out[2], EcamRegion::new(0xC000_0000, 1, 0x20, 0x2F));
    // Bus 0x80 of the second entry: base + (0x80 << 20), not base.
    assert_eq!(out[1].unwrap().function_address(bdf(0x80, 0, 0)), Some(0xB000_0000 + (0x80 << 20)));
    assert_eq!(out[3], None);
    assert_eq!(ecam_regions([], &mut out), Ok(0));
}

#[test]
fn bad_mcfg_allocations_are_rejected() {
    let mut out = [None; 2];
    assert_eq!(ecam_regions([alloc(0xB000_0000, 0, 5, 4)], &mut out), Err(McfgError::BusRange));
    assert_eq!(ecam_regions([alloc(0xB000_0100, 0, 0, 0)], &mut out), Err(McfgError::BadBase));
    assert_eq!(ecam_regions([alloc(!0xFFFu64, 0, 0, 0)], &mut out), Err(McfgError::BadBase));
    let three = [alloc(0x1000_0000, 0, 0, 0), alloc(0x1000_0000, 1, 0, 0), alloc(0x1000_0000, 2, 0, 0)];
    assert_eq!(ecam_regions(three, &mut out), Err(McfgError::TooMany));
    let overlap = [alloc(0x1000_0000, 0, 0, 0x10), alloc(0x2000_0000, 0, 0x10, 0x20)];
    assert_eq!(ecam_regions(overlap, &mut out), Err(McfgError::Overlap));
    // The same buses in another segment do not overlap.
    let other = [alloc(0x1000_0000, 0, 0, 0x10), alloc(0x2000_0000, 1, 0, 0x10)];
    assert_eq!(ecam_regions(other, &mut out), Ok(2));
    for e in [McfgError::BusRange, McfgError::BadBase, McfgError::TooMany, McfgError::Overlap] {
        assert!(!e.as_str().is_empty());
    }
}

#[test]
fn probe_all_fills_up_to_room_and_reports_overflow() {
    let mut bus = FakeBus::new(0, 1);
    let a = bus.add(0, 0, 0, endpoint(1));
    a.set_command(command::MEMORY_SPACE);
    bus.add_bridge(0, 1, 1, 1);
    let c = bus.add(1, 0, 0, endpoint(3));
    c.set_bar(0, FakeBar::Mem32 { address: 0xFE00_0000, size: 0x1000, prefetchable: false });

    let mut got = Vec::new();
    let r = probe_all(&bus, 0, 3, |_, f| got.push((f.bdf, f.header.command)));
    assert_eq!(r, Ok(Enumerated { functions: 3, buses: 2 }));
    assert_eq!(got, [(bdf(0, 0, 0), command::MEMORY_SPACE), (bdf(0, 1, 0), 0), (bdf(1, 0, 0), 0)]);

    // One short: the third function is reported, not probed (its BAR is never written).
    c.writes.borrow_mut().clear();
    let mut got = Vec::new();
    assert_eq!(probe_all(&bus, 0, 2, |_, f| got.push(f.bdf)), Err(TableFull { added: 2, skipped: 1 }));
    assert_eq!(got, [bdf(0, 0, 0), bdf(0, 1, 0)]);
    assert!(c.writes.borrow().is_empty(), "a function beyond the room was probed");
    assert_eq!(probe_all(&bus, 0, 0, |_, _| panic!("added with no room")), Err(TableFull { added: 0, skipped: 3 }));
    assert_eq!(probe_all(&bus, 9, 5, |_, _| panic!("root outside")), Ok(Enumerated { functions: 0, buses: 0 }));
}

// ---- header ----

#[test]
fn header_fields() {
    let f = FakeFunction::new(0x1B36, 0x0010, [0x01, 0x08, 0x02], 0x80);
    f.set_command(0x0106);
    f.set_u16(reg::STATUS, 0x0010);
    f.set_u32(reg::SUBSYSTEM_VENDOR_ID, 0x1100_1AF4);
    let h = Header::read(&f).unwrap();
    assert_eq!((h.vendor_id, h.device_id), (0x1B36, 0x0010));
    assert_eq!((h.class, h.subclass, h.prog_if, h.revision), (0x01, 0x08, 0x02, 0x01));
    assert_eq!((h.command, h.status), (0x0106, 0x0010));
    assert_eq!((h.header_type, h.multifunction), (header_type::GENERAL, true));
    assert_eq!((h.subsystem_vendor_id, h.subsystem_id), (0x1AF4, 0x1100));
    assert_eq!(h.bar_count(), 6);
    assert!(h.has_capabilities());
}

#[test]
fn header_absent_function_and_other_types() {
    let absent = FakeFunction::new(0xFFFF, 0xFFFF, [0xFF; 3], 0xFF);
    assert_eq!(Header::read(&absent), None);

    // A bridge: 2 BARs, no subsystem fields at 0x2C (that is the prefetchable base upper there).
    let bridge = FakeFunction::new(0x8086, 0x1234, [0x06, 0x04, 0x00], 0x01);
    bridge.set_u32(reg::SUBSYSTEM_VENDOR_ID, 0xDEAD_BEEF);
    let h = Header::read(&bridge).unwrap();
    assert_eq!((h.header_type, h.multifunction, h.bar_count()), (header_type::PCI_BRIDGE, false, 2));
    assert_eq!((h.subsystem_vendor_id, h.subsystem_id), (0, 0));

    // CardBus: no BARs sized, no capability walk from 0x34 even with the status bit.
    let cardbus = FakeFunction::new(0x8086, 0x1, [0x06, 0x07, 0x00], 0x02);
    cardbus.set_status(crate::STATUS_CAP_LIST);
    let h = Header::read(&cardbus).unwrap();
    assert_eq!(h.bar_count(), 0);
    assert!(!h.has_capabilities());
}

// ---- BAR decoding ----

#[test]
fn decode_memory_bars() {
    // 16 KiB non-prefetchable 32-bit at 0xFEB0_0000.
    let bar = decode_bar((0xFEB0_0000, 0xFFFF_C000), None).unwrap();
    assert_eq!(bar, Bar { address: 0xFEB0_0000, size: 0x4000, kind: BarKind::Mem32, prefetchable: false });
    // Prefetchable, legacy below-1-MiB type: still 32-bit.
    let bar = decode_bar((0x000C_0008 | 0b010, 0xFFFF_0008 | 0b010), None).unwrap();
    assert_eq!((bar.kind, bar.prefetchable, bar.size, bar.address), (BarKind::Mem32, true, 0x1_0000, 0xC_0000));
    // 64-bit prefetchable, 16 KiB at 0x8_0000_0000.
    let bar = decode_bar((0x0000_000C, 0xFFFF_C00C), Some((0x8, 0xFFFF_FFFF))).unwrap();
    assert_eq!(bar, Bar { address: 0x8_0000_0000, size: 0x4000, kind: BarKind::Mem64, prefetchable: true });
    // 64-bit with an 8 GiB size: the size bits are all in the high half.
    let bar = decode_bar((0x4, 0x4), Some((0x10, 0xFFFF_FFFE))).unwrap();
    assert_eq!((bar.size, bar.address), (8 << 30, 0x10 << 32));
}

#[test]
fn decode_io_bars() {
    // A 16-bit I/O decoder of 32 bytes: upper 16 bits read back 0, size is still right.
    let bar = decode_bar((0xC001, 0x0000_FFE1), None).unwrap();
    assert_eq!(bar, Bar { address: 0xC000, size: 32, kind: BarKind::Io, prefetchable: false });
    // A full 32-bit I/O decoder of 256 bytes.
    let bar = decode_bar((0x1001, 0xFFFF_FF01), None).unwrap();
    assert_eq!((bar.size, bar.address), (256, 0x1000));
}

#[test]
fn decode_unimplemented_and_malformed_bars() {
    assert_eq!(decode_bar((0, 0), None), None);
    assert_eq!(decode_bar((0x1, 0x1), None), None, "I/O BAR with no writable bits");
    assert_eq!(decode_bar((0x8, 0x8), None), None, "only flag bits");
    // Reserved memory type 11b.
    assert_eq!(decode_bar((0x6, 0xFFFF_F006), None), None);
    // A 64-bit BAR with no high register (BAR5).
    assert_eq!(decode_bar((0x4, 0xFFFF_F004), None), None);
    // 64-bit BAR whose both halves read back 0.
    assert_eq!(decode_bar((0x4, 0x4), Some((0, 0))), None);
}

#[test]
fn bar_contains() {
    let bar = Bar { address: 0x1000, size: 0x1000, kind: BarKind::Mem32, prefetchable: false };
    assert!(bar.contains(0, 0x1000) && bar.contains(0xFFC, 4));
    assert!(!bar.contains(0xFFD, 4) && !bar.contains(u64::MAX, 2));
    assert_eq!(bar.end(), Some(0x2000));
    let wrap = Bar { address: u64::MAX - 0xF, size: 0x20, kind: BarKind::Mem64, prefetchable: false };
    assert_eq!(wrap.end(), None);
}

// ---- BAR sizing ----

/// QEMU's NVMe layout: BAR0 64-bit memory 16 KiB, BAR2-5 unimplemented (here BAR4 a 32-bit I/O BAR to mix kinds).
fn mixed_bar_function() -> FakeFunction {
    let f = FakeFunction::new(0x1B36, 0x0010, [0x01, 0x08, 0x02], 0x00);
    f.set_bar(0, FakeBar::Mem64 { address: 0x8_0000_4000, size: 0x4000, prefetchable: false });
    f.set_bar(2, FakeBar::Mem32 { address: 0xFEB0_0000, size: 0x1000, prefetchable: false });
    f.set_bar(3, FakeBar::Io { address: 0xC040, size: 0x20 });
    f.set_bar(4, FakeBar::Mem64 { address: 0x1_0000_0000, size: 1 << 32, prefetchable: true });
    f.set_command(command::MEMORY_SPACE | command::IO_SPACE | command::BUS_MASTER);
    f
}

#[test]
fn sizes_a_mixed_layout() {
    let f = mixed_bar_function();
    let bars = size_bars(&f, 6);
    assert_eq!(
        bars.get(0),
        Some(&Bar { address: 0x8_0000_4000, size: 0x4000, kind: BarKind::Mem64, prefetchable: false })
    );
    assert_eq!(bars.get(1), None, "high half of BAR0");
    assert_eq!(
        bars.get(2),
        Some(&Bar { address: 0xFEB0_0000, size: 0x1000, kind: BarKind::Mem32, prefetchable: false })
    );
    assert_eq!(bars.get(3), Some(&Bar { address: 0xC040, size: 0x20, kind: BarKind::Io, prefetchable: false }));
    assert_eq!(
        bars.get(4),
        Some(&Bar { address: 0x1_0000_0000, size: 1 << 32, kind: BarKind::Mem64, prefetchable: true })
    );
    assert_eq!(bars.get(5), None, "high half of BAR4");
    assert_eq!(bars.iter().map(|(i, _)| i).collect::<Vec<_>>(), [0, 2, 3, 4]);
}

#[test]
fn sizing_restores_bars_and_command_and_never_writes_bars_with_decode_on() {
    let f = mixed_bar_function();
    f.set_u16(reg::STATUS, 0x8010); // a pending error bit (RW1C) and the cap list bit
    let before: Vec<u32> = (0..64).map(|i| f.reg(i * 4)).collect();
    size_bars(&f, 6);
    let after: Vec<u32> = (0..64).map(|i| f.reg(i * 4)).collect();
    assert_eq!(before, after, "configuration space changed");
    assert!(!f.bar_write_with_decode.get(), "a BAR was written while decode was on");
    let writes = f.writes.borrow();
    // Command: decode off first, restored last; never a 32-bit write there (it would clear status error bits).
    assert_eq!(writes.first(), Some(&(reg::COMMAND, u32::from(command::BUS_MASTER), 2)));
    assert_eq!(writes.last(), Some(&(reg::COMMAND, 0x0007, 2)));
    assert!(writes.iter().all(|&(off, _, width)| off != reg::COMMAND || width == 2));
    // Each of the 6 BAR registers: all ones, then the original.
    for i in 0..6u16 {
        let off = reg::BAR0 + 4 * i;
        let w: Vec<u32> = writes.iter().filter(|w| w.0 == off).map(|w| w.1).collect();
        assert_eq!(w, [u32::MAX, before[usize::from(off / 4)]], "BAR{i}");
    }
    assert_eq!(writes.len(), 2 + 12);
}

#[test]
fn sizing_with_decode_already_off_does_not_touch_command() {
    let f = mixed_bar_function();
    f.set_command(command::BUS_MASTER);
    size_bars(&f, 6);
    assert!(f.writes.borrow().iter().all(|w| w.0 != reg::COMMAND));
    assert!(!f.bar_write_with_decode.get());
}

#[test]
fn sizing_counts_and_bar5_64_bit() {
    // A 64-bit BAR in BAR5 has no high register: unusable, but restored.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_u32(reg::BAR0 + 20, 0xF000_0004);
    let bars = size_bars(&f, 6);
    assert_eq!(bars.get(5), None);
    assert_eq!(f.reg(reg::BAR0 + 20), 0xF000_0004);

    // Count 0 touches nothing; counts above 6 are clamped.
    let f = mixed_bar_function();
    assert_eq!(size_bars(&f, 0), Default::default());
    assert!(f.writes.borrow().is_empty());
    assert_eq!(size_bars(&f, 99), size_bars(&f, 6));

    // A 64-bit BAR at the last counted register (bridge, BAR1): the next register is not the BAR's to size.
    let f = FakeFunction::new(1, 2, [6, 4, 0], 1);
    f.set_bar(1, FakeBar::Mem64 { address: 0x4000, size: 0x4000, prefetchable: false });
    f.set_u32(reg::PRIMARY_BUS, 0x00_02_01_00);
    let bars = size_bars(&f, 2);
    assert_eq!(bars.get(1), None);
    assert!(f.writes.borrow().iter().all(|w| w.0 < reg::BAR0 + 8 || w.0 == reg::COMMAND), "wrote past BAR1");
    assert_eq!(f.reg(reg::PRIMARY_BUS), 0x00_02_01_00);
}

fn arb_bar() -> impl Strategy<Value = Option<FakeBar>> {
    prop_oneof![
        Just(None),
        (4u32..31, any::<u32>(), any::<bool>()).prop_map(|(shift, addr, prefetchable)| {
            let size = 1u32 << shift;
            Some(FakeBar::Mem32 { address: addr & !(size - 1), size, prefetchable })
        }),
        (4u32..63, any::<u64>(), any::<bool>()).prop_map(|(shift, addr, prefetchable)| {
            let size = 1u64 << shift;
            Some(FakeBar::Mem64 { address: addr & !(size - 1), size, prefetchable })
        }),
        (2u32..16, any::<u16>()).prop_map(|(shift, addr)| {
            let size = 1u16 << shift;
            Some(FakeBar::Io { address: addr & !(size - 1), size })
        }),
    ]
}

proptest! {
    /// Any layout of BARs is sized exactly and the configuration space is left as it was.
    #[test]
    fn sizing_matches_the_model(layout in prop::collection::vec(arb_bar(), 6), cmd in any::<u16>()) {
        let f = FakeFunction::new(0x1AF4, 0x1041, [2, 0, 0], 0);
        let mut expected: [Option<Bar>; 6] = [None; 6];
        let mut i = 0;
        while i < 6 {
            let bar = layout[i];
            match bar {
                Some(FakeBar::Mem64 { .. }) if i == 5 => {
                    i += 1;
                    continue;
                }
                Some(b) => {
                    f.set_bar(i, b);
                    expected[i] = Some(match b {
                        FakeBar::Mem32 { address, size, prefetchable } => Bar {
                            address: u64::from(address), size: u64::from(size), kind: BarKind::Mem32, prefetchable,
                        },
                        FakeBar::Mem64 { address, size, prefetchable } => Bar {
                            address, size, kind: BarKind::Mem64, prefetchable,
                        },
                        FakeBar::Io { address, size } => Bar {
                            address: u64::from(address), size: u64::from(size), kind: BarKind::Io, prefetchable: false,
                        },
                    });
                    i += if matches!(b, FakeBar::Mem64 { .. }) { 2 } else { 1 };
                }
                None => i += 1,
            }
        }
        f.set_command(cmd & 0x07FF);
        let before: Vec<u32> = (0..64).map(|r| f.reg(r * 4)).collect();
        let bars = size_bars(&f, 6);
        prop_assert_eq!(bars.0, expected);
        prop_assert_eq!(before, (0..64).map(|r| f.reg(r * 4)).collect::<Vec<_>>());
        prop_assert!(!f.bar_write_with_decode.get());
    }
}

// ---- capabilities ----

fn ids(f: &FakeFunction) -> Vec<(u8, u8)> {
    let h = Header::read(f).unwrap();
    Capabilities::new(f, &h).map(|c| (c.id, c.offset)).collect()
}

#[test]
fn capability_list_in_order() {
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x40);
    f.set_cap(0x40, cap_id::PCIE, 0x70, &[]);
    f.set_cap(0x70, cap_id::MSIX, 0x50, &[]);
    f.set_cap(0x50, cap_id::VENDOR, 0x00, &[]);
    assert_eq!(ids(&f), [(cap_id::PCIE, 0x40), (cap_id::MSIX, 0x70), (cap_id::VENDOR, 0x50)]);
}

#[test]
fn capability_pointer_low_bits_are_ignored() {
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x43);
    f.set_cap(0x40, cap_id::MSI, 0x52, &[]);
    f.set_cap(0x50, cap_id::MSIX, 0x00, &[]);
    assert_eq!(ids(&f), [(cap_id::MSI, 0x40), (cap_id::MSIX, 0x50)]);
}

#[test]
fn capability_list_without_status_bit_is_empty() {
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_u8(reg::CAPABILITIES_PTR, 0x40);
    f.set_cap(0x40, cap_id::MSIX, 0, &[]);
    assert_eq!(ids(&f), []);
}

#[test]
fn malformed_capability_lists_terminate() {
    // Points into the standard header.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x40);
    f.set_cap(0x40, cap_id::MSI, 0x10, &[]);
    assert_eq!(ids(&f), [(cap_id::MSI, 0x40)]);
    f.set_cap_ptr(0x3C);
    assert_eq!(ids(&f), []);

    // Self loop.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x40);
    f.set_cap(0x40, cap_id::MSI, 0x40, &[]);
    assert_eq!(ids(&f), [(cap_id::MSI, 0x40)]);

    // Longer cycle: 0x40 → 0x80 → 0x60 → 0x80.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x40);
    f.set_cap(0x40, 1, 0x80, &[]);
    f.set_cap(0x80, 2, 0x60, &[]);
    f.set_cap(0x60, 3, 0x80, &[]);
    assert_eq!(ids(&f), [(1, 0x40), (2, 0x80), (3, 0x60)]);

    // An absent function reads all ones: pointer 0xFC whose next is 0xFC again.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0xFC);
    f.set_cap(0xFC, 0xFF, 0xFF, &[]);
    assert_eq!(ids(&f), [(0xFF, 0xFC)]);
}

#[test]
fn full_capability_list_yields_48_entries() {
    // Every dword in 0x40..0x100 is a capability, chained downwards and back to the top: 48 entries, then the cycle.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0xFC);
    for off in (0x40..0x100u16).step_by(4) {
        let next = if off == 0x40 { 0xFC } else { off as u8 - 4 };
        f.set_cap(off as u8, off as u8, next, &[]);
    }
    let caps = ids(&f);
    assert_eq!(caps.len(), 48);
    assert_eq!(caps.iter().map(|c| c.1).collect::<BTreeSet<_>>().len(), 48);
}

proptest! {
    /// Whatever the 256 bytes hold, the walk ends, yields distinct offsets ≥ 0x40, and at most 48 of them.
    #[test]
    fn any_capability_list_terminates(bytes in prop::collection::vec(any::<u8>(), 192), ptr in any::<u8>()) {
        let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
        for (i, b) in bytes.iter().enumerate() {
            f.set_u8(0x40 + i as u16, *b);
        }
        f.set_cap_ptr(ptr);
        let caps = ids(&f);
        prop_assert!(caps.len() <= 48);
        let offsets: BTreeSet<u8> = caps.iter().map(|c| c.1).collect();
        prop_assert_eq!(offsets.len(), caps.len());
        prop_assert!(caps.iter().all(|c| c.1 >= 0x40 && c.1 % 4 == 0));
    }
}

#[test]
fn msix_capability() {
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    // Message control: table size − 1 = 64 (65 entries), enable and mask bits set (ignored). Table in BAR0 at 0x2000,
    // PBA in BAR4 at 0x3000.
    f.set_cap(0x40, cap_id::MSIX, 0, &[0x40, 0xC0, 0x00, 0x20, 0, 0, 0x04, 0x30, 0, 0]);
    let m = MsixCap::read(&f, 0x40);
    assert_eq!(
        m,
        MsixCap { offset: 0x40, table_size: 65, table_bir: 0, table_offset: 0x2000, pba_bir: 4, pba_offset: 0x3000 }
    );
    assert_eq!(m.table_bytes(), 65 * 16);
    assert_eq!(m.pba_bytes(), 16);
    // Maximum table size 2048.
    f.set_u16(0x42, 0x07FF);
    assert_eq!(MsixCap::read(&f, 0x40).table_size, 2048);
    assert_eq!(MsixCap::read(&f, 0x40).pba_bytes(), 256);
}

/// The body of a virtio capability after `id, next`: `cap_len, cfg_type, bar, id, pad, pad, offset, length`.
fn virtio_body(cap_len: u8, cfg_type: u8, bar: u8, offset: u32, length: u32, mult: Option<u32>) -> Vec<u8> {
    let mut b = vec![cap_len, cfg_type, bar, 0, 0, 0];
    b.extend(offset.to_le_bytes());
    b.extend(length.to_le_bytes());
    if let Some(m) = mult {
        b.extend(m.to_le_bytes());
    }
    b
}

#[test]
fn virtio_capabilities() {
    let f = FakeFunction::new(0x1AF4, 0x1041, [2, 0, 0], 0);
    f.set_cap(0x84, cap_id::VENDOR, 0, &virtio_body(16, virtio_cfg::COMMON, 4, 0, 0x1000, None));
    assert_eq!(
        VirtioCap::read(&f, 0x84),
        Some(VirtioCap {
            cap_offset: 0x84,
            cfg_type: virtio_cfg::COMMON,
            bar: 4,
            offset: 0,
            length: 0x1000,
            notify_off_multiplier: 0
        })
    );
    f.set_cap(0x70, cap_id::VENDOR, 0, &virtio_body(20, virtio_cfg::NOTIFY, 4, 0x3000, 0x1000, Some(4)));
    let n = VirtioCap::read(&f, 0x70).unwrap();
    assert_eq!((n.cfg_type, n.offset, n.length, n.notify_off_multiplier), (virtio_cfg::NOTIFY, 0x3000, 0x1000, 4));

    // Too short for its type, reserved BAR, or running past the end of configuration space: ignored.
    f.set_cap(0x40, cap_id::VENDOR, 0, &virtio_body(16, virtio_cfg::NOTIFY, 4, 0, 0, Some(4)));
    assert_eq!(VirtioCap::read(&f, 0x40), None);
    f.set_cap(0x40, cap_id::VENDOR, 0, &virtio_body(15, virtio_cfg::COMMON, 4, 0, 0, None));
    assert_eq!(VirtioCap::read(&f, 0x40), None);
    f.set_cap(0x40, cap_id::VENDOR, 0, &virtio_body(16, virtio_cfg::COMMON, 6, 0, 0, None));
    assert_eq!(VirtioCap::read(&f, 0x40), None);
    f.set_cap(0xF4, cap_id::VENDOR, 0, &[16, virtio_cfg::COMMON, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(VirtioCap::read(&f, 0xF4), None);
}

// ---- probe ----

/// QEMU's modern virtio-net (`disable-legacy=on`): BAR1 32-bit MSI-X memory, BAR4 64-bit prefetchable with the virtio
/// structures, capabilities MSI-X, vendor × 5 (common, notify, ISR, device, PCI cfg).
fn virtio_net() -> FakeFunction {
    let f = FakeFunction::new(0x1AF4, 0x1041, [0x02, 0x00, 0x00], 0x00);
    f.set_u32(reg::SUBSYSTEM_VENDOR_ID, 0x1100_1AF4);
    f.set_bar(1, FakeBar::Mem32 { address: 0xC100_0000, size: 0x1000, prefetchable: false });
    f.set_bar(4, FakeBar::Mem64 { address: 0x8_0000_0000, size: 0x4000, prefetchable: true });
    f.set_command(command::MEMORY_SPACE | command::BUS_MASTER);
    f.set_cap_ptr(0x98);
    f.set_cap(0x98, cap_id::MSIX, 0x84, &[0x03, 0x00, 0x01, 0, 0, 0, 0x01, 0x08, 0, 0]);
    f.set_cap(0x84, cap_id::VENDOR, 0x70, &virtio_body(20, virtio_cfg::PCI_CFG, 0, 0, 0, Some(0)));
    f.set_cap(0x70, cap_id::VENDOR, 0x60, &virtio_body(20, virtio_cfg::NOTIFY, 4, 0x3000, 0x1000, Some(4)));
    f.set_cap(0x60, cap_id::VENDOR, 0x50, &virtio_body(16, virtio_cfg::DEVICE, 4, 0x2000, 0x1000, None));
    f.set_cap(0x50, cap_id::VENDOR, 0x40, &virtio_body(16, virtio_cfg::ISR, 4, 0x1000, 0x1000, None));
    f.set_cap(0x40, cap_id::VENDOR, 0x00, &virtio_body(16, virtio_cfg::COMMON, 4, 0x0000, 0x1000, None));
    f
}

#[test]
fn probe_virtio_net() {
    let f = virtio_net();
    let bdf = Bdf::new(0, 3, 0).unwrap();
    let p = probe(&f, bdf).unwrap();
    assert_eq!(p.bdf, bdf);
    assert_eq!((p.header.vendor_id, p.header.device_id, p.header.class), (0x1AF4, 0x1041, 0x02));
    assert_eq!(p.bars.get(4).map(|b| (b.kind, b.prefetchable, b.size)), Some((BarKind::Mem64, true, 0x4000)));
    assert_eq!(p.bars.get(1).map(|b| b.size), Some(0x1000));
    assert_eq!(p.capability_count, 6);
    assert_eq!(p.bridge, None);
    let m = p.msix.unwrap();
    assert_eq!((m.table_size, m.table_bir, m.table_offset, m.pba_bir, m.pba_offset), (4, 1, 0, 1, 0x800));
    assert_eq!(p.virtio.len(), 5);
    let types: Vec<u8> = p.virtio.iter().map(|c| c.cfg_type).collect();
    assert_eq!(types, [5, 2, 4, 3, 1]);
    assert_eq!(p.virtio.find(virtio_cfg::COMMON).map(|c| (c.bar, c.offset, c.length)), Some((4, 0, 0x1000)));
    assert_eq!(p.virtio.find(virtio_cfg::NOTIFY).map(|c| c.notify_off_multiplier), Some(4));
    assert_eq!(p.virtio.find(9), None);
    assert_eq!(f.reg(reg::COMMAND) as u16, command::MEMORY_SPACE | command::BUS_MASTER);
}

#[test]
fn vendor_capabilities_of_other_vendors_are_not_virtio() {
    let f = virtio_net();
    f.set_u16(reg::VENDOR_ID, 0x8086);
    let p = probe(&f, Bdf::new(0, 3, 0).unwrap()).unwrap();
    assert!(p.virtio.is_empty());
    assert_eq!(p.capability_count, 6);
    assert!(p.msix.is_some());
}

#[test]
fn virtio_caps_beyond_capacity_are_counted() {
    let f = FakeFunction::new(0x1AF4, 0x1041, [2, 0, 0], 0);
    let n = MAX_VIRTIO_CAPS + 2;
    f.set_cap_ptr(0x40);
    for i in 0..n {
        let off = 0x40 + 16 * i as u8;
        let next = if i + 1 == n { 0 } else { off + 16 };
        f.set_cap(off, cap_id::VENDOR, next, &virtio_body(16, virtio_cfg::DEVICE, 0, i as u32, 4, None));
    }
    let p = probe(&f, Bdf::new(0, 0, 0).unwrap()).unwrap();
    assert_eq!((p.virtio.len(), p.virtio.dropped), (MAX_VIRTIO_CAPS, 2));
    assert_eq!(p.virtio.iter().map(|c| c.offset).collect::<Vec<_>>(), (0..MAX_VIRTIO_CAPS as u32).collect::<Vec<_>>());
}

#[test]
fn probe_bridge_and_absent() {
    let mut bus = FakeBus::new(0, 255);
    let b = bus.add_bridge(0, 1, 2, 5);
    b.set_bar(0, FakeBar::Mem32 { address: 0xFE00_0000, size: 0x1000, prefetchable: false });
    let p = probe(&*b, Bdf::new(0, 1, 0).unwrap()).unwrap();
    assert_eq!(p.bridge, Some(BridgeBuses { primary: 0, secondary: 2, subordinate: 5 }));
    assert_eq!(p.bars.get(0).map(|b| b.size), Some(0x1000));
    assert_eq!(p.bars.iter().count(), 1);
    let absent = FakeFunction::new(0xFFFF, 0xFFFF, [0xFF; 3], 0xFF);
    assert_eq!(probe(&absent, Bdf::new(0, 2, 0).unwrap()), None);
    assert!(absent.writes.borrow().is_empty(), "probing an absent function wrote to it");
}

// ---- enumeration ----

fn endpoint(vendor: u16) -> FakeFunction {
    FakeFunction::new(vendor, 0x0001, [0xFF, 0, 0], 0x00)
}

fn found_by_walk(bus: &FakeBus, root: u8) -> (Vec<Bdf>, usize) {
    let mut found = Vec::new();
    let n = walk(bus, root, |bdf, cfg| {
        assert_ne!(cfg.read_u16(reg::VENDOR_ID), 0xFFFF);
        found.push(bdf);
    });
    (found, n)
}

fn found_by_scan(bus: &FakeBus) -> Vec<Bdf> {
    let mut found = Vec::new();
    scan_buses(bus, bus.first_bus..=bus.last_bus, |bdf, _| found.push(bdf));
    found
}

fn bdf(b: u8, d: u8, f: u8) -> Bdf {
    Bdf::new(b, d, f).unwrap()
}

#[test]
fn walk_follows_bridges_and_touches_only_reachable_buses() {
    let mut bus = FakeBus::new(0, 255);
    bus.add(0, 0, 0, endpoint(0x8086));
    bus.add_bridge(0, 2, 1, 3);
    bus.add(1, 0, 0, endpoint(0x1B36));
    bus.add_bridge(1, 5, 3, 3);
    bus.add(3, 7, 0, endpoint(0x1AF4));
    // Bus 9 is reachable through no bridge.
    bus.add(9, 0, 0, endpoint(0x1234));
    let (found, buses) = found_by_walk(&bus, 0);
    assert_eq!(found, [bdf(0, 0, 0), bdf(0, 2, 0), bdf(1, 0, 0), bdf(1, 5, 0), bdf(3, 7, 0)]);
    assert_eq!(buses, 3);
    assert_eq!(bus.touched_buses(), [0, 1, 3]);
    // One vendor-ID read per absent device: 32 slots per bus, no more.
    assert_eq!(bus.touched.borrow().len(), 3 * 32);

    // The brute-force scan finds the orphan too.
    let scanned = found_by_scan(&bus);
    assert_eq!(scanned.len(), 6);
    assert!(scanned.contains(&bdf(9, 0, 0)));
}

#[test]
fn walk_handles_multifunction_devices() {
    let mut bus = FakeBus::new(0, 0);
    bus.add(0, 1, 0, FakeFunction::new(0x8086, 1, [6, 1, 0], 0x80));
    bus.add(0, 1, 3, endpoint(0x8086));
    bus.add(0, 1, 7, endpoint(0x8086));
    // Single-function device: function 2 is not looked at even if something answers there.
    bus.add(0, 2, 0, endpoint(0x1B36));
    bus.add(0, 2, 2, endpoint(0x1B36));
    // No function 0: the device is absent.
    bus.add(0, 3, 1, endpoint(0x1AF4));
    let (found, _) = found_by_walk(&bus, 0);
    assert_eq!(found, [bdf(0, 1, 0), bdf(0, 1, 3), bdf(0, 1, 7), bdf(0, 2, 0)]);
    assert_eq!(found_by_scan(&bus), found);
}

#[test]
fn walk_survives_bad_bridges() {
    let mut bus = FakeBus::new(0, 7);
    // Cycle: bus 1's bridge points back at bus 0; bus 1 listed twice.
    bus.add_bridge(0, 1, 1, 1);
    bus.add_bridge(0, 2, 1, 1);
    bus.add_bridge(1, 0, 0, 0);
    // A bridge to itself (bus 2 → 2) and one beyond the region (bus 8).
    bus.add_bridge(1, 1, 2, 2);
    bus.add_bridge(2, 0, 2, 2);
    bus.add_bridge(2, 1, 8, 8);
    // An unprogrammed bridge (secondary 0).
    bus.add_bridge(2, 2, 0, 0);
    let (found, buses) = found_by_walk(&bus, 0);
    assert_eq!(buses, 3);
    assert_eq!(found.len(), 7);
    assert_eq!(bus.touched_buses(), [0, 1, 2]);
}

#[test]
fn walk_from_a_root_outside_the_region_finds_nothing() {
    let mut bus = FakeBus::new(0x10, 0x1F);
    bus.add(0x10, 0, 0, endpoint(1));
    assert_eq!(found_by_walk(&bus, 0), (vec![], 0));
    assert_eq!(found_by_walk(&bus, 0x10).0, [bdf(0x10, 0, 0)]);
    assert!(bus.touched_buses().iter().all(|&b| b == 0x10));
}

proptest! {
    /// On a random tree of buses (every bus behind a programmed bridge), walking from the root finds exactly what the
    /// brute-force scan finds, each function once.
    #[test]
    fn walk_matches_scan_on_trees(
        parents in prop::collection::vec(any::<prop::sample::Index>(), 0..20),
        endpoints in prop::collection::vec((any::<prop::sample::Index>(), 0u8..32, 0u8..8, any::<bool>()), 0..40),
    ) {
        let n_buses = parents.len() + 1;
        let mut bus = FakeBus::new(0, n_buses as u8 - 1);
        let mut next_slot = vec![0u8; n_buses];
        for (i, parent) in parents.iter().enumerate() {
            let child = (i + 1) as u8;
            let parent = parent.index(i + 1);
            let slot = next_slot[parent];
            prop_assume!(slot < 32);
            next_slot[parent] += 1;
            bus.add_bridge(parent as u8, slot, child, child);
        }
        for (b, dev, func, multi) in endpoints {
            let b = b.index(n_buses) as u8;
            if bus.functions.contains_key(&bdf(b, dev, 0)) && func == 0 {
                continue;
            }
            if func != 0 {
                // Function 0 first, multifunction, if the slot is free.
                if bus.functions.contains_key(&bdf(b, dev, 0)) {
                    continue;
                }
                bus.add(b, dev, 0, FakeFunction::new(1, 1, [0xFF, 0, 0], 0x80));
            }
            bus.add(b, dev, func, FakeFunction::new(1, 1, [0xFF, 0, 0], if multi { 0x80 } else { 0 }));
        }
        let (mut walked, _) = found_by_walk(&bus, 0);
        let mut scanned = found_by_scan(&bus);
        walked.sort();
        scanned.sort();
        let mut dedup = walked.clone();
        dedup.dedup();
        prop_assert_eq!(&dedup, &walked);
        prop_assert_eq!(walked, scanned);
    }
}

#[test]
fn fake_status_is_write_one_to_clear() {
    // Guards the fake itself: a 32-bit write to the command dword would clear pending status errors.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_u16(reg::STATUS, 0x8010);
    f.write_u16(reg::COMMAND, 0x2);
    assert_eq!(f.reg(reg::COMMAND) >> 16, 0x8010);
    f.write_u32(reg::COMMAND, 0x8000_0002);
    assert_eq!(f.reg(reg::COMMAND) >> 16, 0x0010);
}

#[test]
fn host_bridges_keep_decode_while_sized() {
    let f = FakeFunction::new(0x8086, 0x29C0, [0x06, 0x00, 0x00], 0x00);
    f.set_bar(0, FakeBar::Mem32 { address: 0xFED0_0000, size: 0x4000, prefetchable: false });
    f.set_command(command::MEMORY_SPACE | command::IO_SPACE);
    let p = probe(&f, Bdf::new(0, 0, 0).unwrap()).unwrap();
    assert_eq!(p.bars.get(0).map(|b| b.size), Some(0x4000));
    assert!(f.writes.borrow().iter().all(|w| w.0 != reg::COMMAND), "host bridge decode was toggled");
    // Any other class has decode turned off around the BAR writes.
    let g = FakeFunction::new(0x8086, 0x1234, [0x06, 0x01, 0x00], 0x00);
    g.set_bar(0, FakeBar::Mem32 { address: 0xFED0_0000, size: 0x4000, prefetchable: false });
    g.set_command(command::MEMORY_SPACE);
    probe(&g, Bdf::new(0, 31, 0).unwrap()).unwrap();
    assert!(!g.bar_write_with_decode.get());
    assert_eq!(g.writes.borrow().iter().filter(|w| w.0 == reg::COMMAND).count(), 2);
}

// ---- hardening (test-engineer, roadmap 3.1) ----

#[test]
fn small_io_bars_use_the_io_flag_mask() {
    // A 4-byte I/O BAR at 0xC044: only bits 1:0 are flags. Masking with the memory flags (bits 3:0) would give 16 bytes
    // at 0xC040.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_bar(0, FakeBar::Io { address: 0xC044, size: 4 });
    f.set_bar(1, FakeBar::Io { address: 0xC048, size: 8 });
    f.set_command(command::IO_SPACE);
    let bars = size_bars(&f, 2);
    assert_eq!(bars.get(0), Some(&Bar { address: 0xC044, size: 4, kind: BarKind::Io, prefetchable: false }));
    assert_eq!(bars.get(1), Some(&Bar { address: 0xC048, size: 8, kind: BarKind::Io, prefetchable: false }));
    assert_eq!(decode_bar((0xC045, 0x0000_FFFD), None).map(|b| (b.address, b.size)), Some((0xC044, 4)));
    // An I/O BAR never reports prefetchable, even with bit 3 set in its address.
    assert_eq!(
        decode_bar((0xC009, 0xFFF9), None).map(|b| (b.address, b.size, b.prefetchable)),
        Some((0xC008, 8, false))
    );
}

#[test]
fn sixty_four_bit_bar_size_combines_both_halves() {
    // Sizes whose lowest writable bit is in the high half (≥ 4 GiB): sizing the low half alone finds no writable bit.
    for shift in [32u32, 33, 40, 62] {
        let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
        let size = 1u64 << shift;
        f.set_bar(2, FakeBar::Mem64 { address: size, size, prefetchable: true });
        f.set_command(command::MEMORY_SPACE);
        let bars = size_bars(&f, 6);
        assert_eq!(
            bars.get(2),
            Some(&Bar { address: size, size, kind: BarKind::Mem64, prefetchable: true }),
            "2^{shift}-byte BAR"
        );
        assert_eq!(bars.iter().count(), 1, "high half sized as a BAR of its own");
    }
    // A size just below 4 GiB: lowest writable bit in the low half, high half all writable.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_bar(0, FakeBar::Mem64 { address: 0x1_8000_0000, size: 1 << 31, prefetchable: false });
    assert_eq!(size_bars(&f, 6).get(0).map(|b| (b.address, b.size)), Some((0x1_8000_0000, 1 << 31)));
}

#[test]
fn high_half_register_is_never_decoded_as_a_bar() {
    // The high half of BAR0 holds 0x0000_0001 (address bit 32): decoded on its own it would look like an I/O BAR.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_bar(0, FakeBar::Mem64 { address: 0x1_0000_0000, size: 0x1000, prefetchable: false });
    f.set_bar(2, FakeBar::Mem32 { address: 0xFE00_0000, size: 0x1000, prefetchable: false });
    assert_eq!(f.reg(reg::BAR0 + 4), 1);
    let bars = size_bars(&f, 6);
    assert_eq!(bars.iter().map(|(i, b)| (i, b.kind)).collect::<Vec<_>>(), [(0, BarKind::Mem64), (2, BarKind::Mem32)]);
    assert_eq!(bars.get(0).map(|b| b.address), Some(0x1_0000_0000));
}

#[test]
fn sizing_with_only_io_decode_on_clears_and_restores_it() {
    let f = mixed_bar_function();
    f.set_command(command::IO_SPACE | command::INTX_DISABLE);
    size_bars(&f, 6);
    assert!(!f.bar_write_with_decode.get());
    let cmd_writes: Vec<u32> = f.writes.borrow().iter().filter(|w| w.0 == reg::COMMAND).map(|w| w.1).collect();
    assert_eq!(cmd_writes, [u32::from(command::INTX_DISABLE), u32::from(command::IO_SPACE | command::INTX_DISABLE)]);
    assert_eq!(f.reg(reg::COMMAND) as u16, command::IO_SPACE | command::INTX_DISABLE);
}

#[test]
fn sizing_leaves_registers_after_the_bars_alone() {
    // Type 0: exactly BAR0..BAR5 (0x10..0x28) and the command register are written; 0x28 (CardBus CIS) is not.
    let f = mixed_bar_function();
    f.set_u32(0x28, 0x1234_5678);
    size_bars(&f, 6);
    let offsets: BTreeSet<u16> = f.writes.borrow().iter().map(|w| w.0).collect();
    let expected: BTreeSet<u16> = [reg::COMMAND].into_iter().chain((0..6).map(|i| reg::BAR0 + 4 * i)).collect();
    assert_eq!(offsets, expected);
}

#[test]
fn walk_does_not_follow_a_bridge_to_bus_0() {
    // Rooted at bus 2 of a 0..=7 region: an unprogrammed bridge (secondary 0) must not pull in bus 0.
    let mut bus = FakeBus::new(0, 7);
    bus.add(0, 0, 0, endpoint(0x8086));
    bus.add_bridge(2, 0, 0, 0);
    bus.add_bridge(2, 1, 3, 3);
    bus.add(3, 0, 0, endpoint(0x1B36));
    let (found, buses) = found_by_walk(&bus, 2);
    assert_eq!(found, [bdf(2, 0, 0), bdf(2, 1, 0), bdf(3, 0, 0)]);
    assert_eq!(buses, 2);
    assert_eq!(bus.touched_buses(), [2, 3]);
}

#[test]
fn walk_visits_breadth_first_and_reports_bridges_before_their_buses() {
    // Bus 0: bridges at 0:1 (→1) and 0:2 (→2). Bus 1: bridge at 1:0 (→3). Breadth-first: bus 0, 1, 2, then 3.
    let mut bus = FakeBus::new(0, 255);
    bus.add_bridge(0, 1, 1, 3);
    bus.add_bridge(0, 2, 2, 2);
    bus.add_bridge(1, 0, 3, 3);
    bus.add(2, 4, 0, endpoint(2));
    bus.add(3, 5, 0, endpoint(3));
    let (found, buses) = found_by_walk(&bus, 0);
    assert_eq!(found, [bdf(0, 1, 0), bdf(0, 2, 0), bdf(1, 0, 0), bdf(2, 4, 0), bdf(3, 5, 0)]);
    assert_eq!(buses, 4);
}

#[test]
fn multifunction_bit_only_counts_on_function_0() {
    // Function 0 single-function, but function 1 claims multifunction: functions 1..8 are still not probed.
    let mut bus = FakeBus::new(0, 0);
    bus.add(0, 4, 0, endpoint(1));
    bus.add(0, 4, 1, FakeFunction::new(1, 1, [0xFF, 0, 0], 0x80));
    let (found, _) = found_by_walk(&bus, 0);
    assert_eq!(found, [bdf(0, 4, 0)]);
    // Only function 0 of each device is looked at: 32 slots.
    assert_eq!(bus.touched.borrow().len(), 32);

    // A multifunction device: all 8 function slots are looked at, absent ones skipped.
    let mut bus = FakeBus::new(0, 0);
    bus.add(0, 4, 0, FakeFunction::new(1, 1, [0xFF, 0, 0], 0x80));
    bus.add(0, 4, 6, endpoint(1));
    let (found, _) = found_by_walk(&bus, 0);
    assert_eq!(found, [bdf(0, 4, 0), bdf(0, 4, 6)]);
    assert_eq!(bus.touched.borrow().len(), 32 + 7);
}

#[test]
fn multifunction_bridge_on_a_non_zero_function_is_followed() {
    let mut bus = FakeBus::new(0, 255);
    bus.add(0, 3, 0, FakeFunction::new(1, 1, [6, 4, 0], 0x81));
    let br = FakeFunction::new(1, 2, [6, 4, 0], 0x01);
    br.set_u32(reg::PRIMARY_BUS, 0x00_05_05_00);
    bus.add(0, 3, 2, br);
    bus.add(5, 9, 0, endpoint(7));
    let (found, buses) = found_by_walk(&bus, 0);
    assert_eq!(found, [bdf(0, 3, 0), bdf(0, 3, 2), bdf(5, 9, 0)]);
    assert_eq!(buses, 2);
}

#[test]
fn scan_buses_skips_buses_outside_the_access_and_honours_its_range() {
    let mut bus = FakeBus::new(0x10, 0x1F);
    bus.add(0x10, 0, 0, endpoint(1));
    bus.add(0x1F, 31, 0, endpoint(2));
    bus.add(0x15, 3, 0, endpoint(3));
    let mut found = Vec::new();
    scan_buses(&bus, 0..=0x12, |b, _| found.push(b));
    assert_eq!(found, [bdf(0x10, 0, 0)]);
    assert!(bus.touched_buses().iter().all(|b| (0x10..=0x12).contains(b)));
    found.clear();
    scan_buses(&bus, 0x10..=0xFF, |b, _| found.push(b));
    assert_eq!(found, [bdf(0x10, 0, 0), bdf(0x15, 3, 0), bdf(0x1F, 31, 0)]);
}

#[test]
fn ecam_addresses_use_the_absolute_bus_at_every_boundary() {
    // Buses 0x80..=0xFF: bus 0x80 is at base + 128 MiB (base is bus 0's address), bus 0xFF at base + 255 MiB; the
    // window starts at bus 0x80 and offsets into it subtract the start bus.
    let r = EcamRegion::new(0xC000_0000, 0, 0x80, 0xFF).unwrap();
    assert_eq!(r.size(), 128 << 20);
    assert_eq!(r.window_start(), 0xC000_0000 + (0x80 << 20));
    for b in [0x80u8, 0x81, 0xC3, 0xFF] {
        let addr = r.function_address(bdf(b, 31, 7)).unwrap();
        assert_eq!(addr, 0xC000_0000 + (u64::from(b) << 20 | 31 << 15 | 7 << 12), "bus {b:#x}");
        let off = r.window_offset(bdf(b, 31, 7)).unwrap();
        assert_eq!(off, u64::from(b - 0x80) << 20 | 31 << 15 | 7 << 12, "bus {b:#x}");
        assert_eq!(r.window_start() + off, addr);
        assert!(off + crate::ECAM_FUNCTION_SIZE <= r.size(), "bus {b:#x} past the window");
    }
    assert_eq!(r.function_address(bdf(0x7F, 31, 7)), None);
    assert_eq!(r.window_offset(bdf(0, 0, 0)), None);
    // A single-bus region at 255: its only bus sits 255 MiB above base.
    let r = EcamRegion::new(0, 0, 255, 255).unwrap();
    assert_eq!(r.function_address(bdf(255, 0, 1)), Some(255 << 20 | 1 << 12));
    assert_eq!(r.window_offset(bdf(255, 0, 1)), Some(1 << 12));
    assert_eq!(r.function_address(bdf(254, 0, 0)), None);
}

proptest! {
    /// Every function of a region gets a distinct 4 KiB slot inside its window, at `base + (bus << 20 | ...)`.
    #[test]
    fn ecam_offsets_are_distinct_and_inside(start in any::<u8>(), extra in any::<u8>(), b in any::<u8>(),
        d in 0u8..32, f in 0u8..8, d2 in 0u8..32, f2 in 0u8..8, base_mib in 0u64..4096) {
        let end = start.saturating_add(extra);
        let base = base_mib << 20;
        let r = EcamRegion::new(base, 0, start, end).unwrap();
        let in_region = |bus: u8| start <= bus && bus <= end;
        let bus = b;
        match r.window_offset(bdf(bus, d, f)) {
            None => {
                prop_assert!(!in_region(bus));
                prop_assert_eq!(r.function_address(bdf(bus, d, f)), None);
            }
            Some(off) => {
                prop_assert!(in_region(bus));
                prop_assert_eq!(off % crate::ECAM_FUNCTION_SIZE, 0);
                prop_assert!(off + crate::ECAM_FUNCTION_SIZE <= r.size());
                prop_assert_eq!(off >> 20, u64::from(bus - start));
                let addr = r.function_address(bdf(bus, d, f)).unwrap();
                prop_assert_eq!(addr, base + (u64::from(bus) << 20 | u64::from(d) << 15 | u64::from(f) << 12));
                prop_assert_eq!(addr, r.window_start() + off);
                if (d, f) != (d2, f2) {
                    prop_assert_ne!(Some(off), r.window_offset(bdf(bus, d2, f2)));
                }
            }
        }
    }
}

#[test]
fn virtio_find_returns_the_first_capability_of_each_type() {
    // Two common and two notify structures (a device may offer several, preferred first): `find` takes the first in
    // list order, not the last nor the lowest offset.
    let f = FakeFunction::new(0x1AF4, 0x1041, [2, 0, 0], 0);
    f.set_cap_ptr(0x80);
    f.set_cap(0x80, cap_id::VENDOR, 0x40, &virtio_body(16, virtio_cfg::COMMON, 2, 0x100, 0x38, None));
    f.set_cap(0x40, cap_id::VENDOR, 0xC0, &virtio_body(16, virtio_cfg::COMMON, 4, 0x200, 0x38, None));
    f.set_cap(0xC0, cap_id::VENDOR, 0x58, &virtio_body(20, virtio_cfg::NOTIFY, 4, 0x3000, 0x1000, Some(2)));
    f.set_cap(0x58, cap_id::VENDOR, 0x00, &virtio_body(20, virtio_cfg::NOTIFY, 2, 0x4000, 0x1000, Some(8)));
    let p = probe(&f, bdf(0, 3, 0)).unwrap();
    assert_eq!(p.virtio.len(), 4);
    assert_eq!(p.virtio.find(virtio_cfg::COMMON).map(|c| (c.cap_offset, c.bar, c.offset)), Some((0x80, 2, 0x100)));
    let n = p.virtio.find(virtio_cfg::NOTIFY).unwrap();
    assert_eq!((n.cap_offset, n.bar, n.offset, n.notify_off_multiplier), (0xC0, 4, 0x3000, 2));
}

#[test]
fn notify_multiplier_is_read_only_for_notify_capabilities() {
    // A device-config capability with a 20-byte `cap_len` and a non-zero dword after `length`: not a multiplier.
    let f = FakeFunction::new(0x1AF4, 0x1041, [2, 0, 0], 0);
    f.set_cap(0x40, cap_id::VENDOR, 0, &virtio_body(20, virtio_cfg::DEVICE, 4, 0x2000, 0x100, Some(0xDEAD)));
    let c = VirtioCap::read(&f, 0x40).unwrap();
    assert_eq!((c.cfg_type, c.offset, c.length, c.notify_off_multiplier), (virtio_cfg::DEVICE, 0x2000, 0x100, 0));
    // The notify capability's multiplier is the dword at +16, distinct from `offset` and `length`.
    f.set_cap(0x40, cap_id::VENDOR, 0, &virtio_body(20, virtio_cfg::NOTIFY, 4, 0x3000, 0x1000, Some(0x7777_0004)));
    assert_eq!(VirtioCap::read(&f, 0x40).unwrap().notify_off_multiplier, 0x7777_0004);
    // A notify capability ending exactly at the end of configuration space is accepted; one byte further is not.
    f.set_cap(0xEC, cap_id::VENDOR, 0, &virtio_body(20, virtio_cfg::NOTIFY, 1, 0x10, 0x20, Some(4)));
    assert_eq!(VirtioCap::read(&f, 0xEC).map(|c| c.notify_off_multiplier), Some(4));
    f.set_cap(0xF0, cap_id::VENDOR, 0, &virtio_body(16, virtio_cfg::COMMON, 1, 0x10, 0x20, None));
    assert_eq!(VirtioCap::read(&f, 0xF0).map(|c| c.offset), Some(0x10));
    f.set_cap(0xF0, cap_id::VENDOR, 0, &[20, virtio_cfg::NOTIFY, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(VirtioCap::read(&f, 0xF0), None, "notify capability past 0x100");
    // BAR 5 is the last valid one.
    f.set_cap(0x40, cap_id::VENDOR, 0, &virtio_body(16, virtio_cfg::ISR, 5, 0, 4, None));
    assert_eq!(VirtioCap::read(&f, 0x40).map(|c| c.bar), Some(5));
}

#[test]
fn msix_bir_and_offset_decode() {
    // Every BIR value with an offset using all the high bits: BIR is bits 2:0, offset the rest (8-byte aligned).
    for bir in 0..8u32 {
        let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
        let table = 0xFFFF_FFF8 | bir;
        let pba = 0x0000_1008 | (7 - bir);
        let mut body = vec![0x00, 0x00];
        body.extend(table.to_le_bytes());
        body.extend(pba.to_le_bytes());
        f.set_cap(0x60, cap_id::MSIX, 0, &body);
        let m = MsixCap::read(&f, 0x60);
        assert_eq!((m.table_bir, m.table_offset), (bir as u8, 0xFFFF_FFF8), "table BIR {bir}");
        assert_eq!((m.pba_bir, m.pba_offset), ((7 - bir) as u8, 0x1008), "PBA BIR {}", 7 - bir);
        assert_eq!((m.table_size, m.table_bytes(), m.pba_bytes()), (1, 16, 8));
    }
    // PBA size rounds up to whole qwords: 64 entries fit in one, 65 need two.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap(0x60, cap_id::MSIX, 0, &[63, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(MsixCap::read(&f, 0x60).pba_bytes(), 8);
    f.set_u16(0x62, 64);
    assert_eq!(MsixCap::read(&f, 0x60).pba_bytes(), 16);
    // Message control bits 15:11 (enable, function mask, reserved) are not part of the table size.
    f.set_u16(0x62, 0xF800 | 5);
    assert_eq!(MsixCap::read(&f, 0x60).table_size, 6);
}

#[test]
fn probe_keeps_the_first_msix_capability() {
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x40);
    f.set_cap(0x40, cap_id::MSIX, 0x50, &[0x03, 0, 0x01, 0, 0, 0, 0x01, 0x08, 0, 0]);
    f.set_cap(0x50, cap_id::MSIX, 0x00, &[0x0F, 0, 0x02, 0, 0, 0, 0x02, 0x08, 0, 0]);
    let p = probe(&f, bdf(0, 1, 0)).unwrap();
    assert_eq!(p.capability_count, 2);
    assert_eq!(p.msix.map(|m| (m.offset, m.table_size, m.table_bir)), Some((0x40, 4, 1)));
}

#[test]
fn capability_next_pointer_low_bits_are_masked_at_every_hop() {
    // Every pointer, the first and each `next`, carries junk in bits 1:0.
    let f = FakeFunction::new(1, 2, [0, 0, 0], 0);
    f.set_cap_ptr(0x41);
    f.set_cap(0x40, 1, 0x62, &[]);
    f.set_cap(0x60, 2, 0x83, &[]);
    f.set_cap(0x80, 3, 0x03, &[]);
    assert_eq!(ids(&f), [(1, 0x40), (2, 0x60), (3, 0x80)]);
    // Status bit 4 alone decides: any other status bit does not enable the walk.
    let g = FakeFunction::new(1, 2, [0, 0, 0], 0);
    g.set_u8(reg::CAPABILITIES_PTR, 0x40);
    g.set_cap(0x40, cap_id::MSIX, 0, &[]);
    g.set_status(!crate::STATUS_CAP_LIST);
    assert_eq!(ids(&g), []);
    g.set_status(crate::STATUS_CAP_LIST);
    assert_eq!(ids(&g), [(cap_id::MSIX, 0x40)]);
}

// ---- MSI-X entries and x86 MSI messages ----

#[test]
fn msi_message_is_the_sdm_physical_fixed_edge_format() {
    use crate::{MSI_ADDRESS_BASE, MsiMessage, msi_message};
    // SDM Vol. 3A 11.11.1: 0xFEE in bits 31:20, destination ID in 19:12, RH = DM = 0 (physical).
    assert_eq!(msi_message(0, 0x32), Some(MsiMessage { address: 0xFEE0_0000, data: 0x32 }));
    assert_eq!(msi_message(3, 0x32), Some(MsiMessage { address: 0xFEE0_3000, data: 0x32 }));
    assert_eq!(msi_message(0xFE, 0xFE), Some(MsiMessage { address: 0xFEEF_E000, data: 0xFE }));
    // 11.11.2: delivery mode 000 (fixed), trigger mode 0 (edge), level bit 0: only the vector in the data.
    let m = msi_message(1, 0x40).unwrap();
    assert_eq!(m.data & !0xFF, 0, "delivery mode, level and trigger bits all zero");
    assert_eq!(m.address & 0xC, 0, "redirection hint and destination mode clear");
    assert_eq!(m.address & 0xFFF0_0000, MSI_ADDRESS_BASE);
    // 0xFF is the broadcast ID, and IDs past 8 bits need interrupt remapping (x2APIC): refused.
    assert_eq!(msi_message(0xFF, 0x32), None);
    assert_eq!(msi_message(0x100, 0x32), None);
    assert_eq!(msi_message(u32::MAX, 0x32), None);
    // Vectors 0..=15 are illegal for fixed delivery.
    assert_eq!(msi_message(0, 0x0F), None);
    assert!(msi_message(0, 0x10).is_some());
}

proptest! {
    /// Against an independent formula (Linux `__irq_msi_compose_msg`, x86: `0xfee00000 | dest_id << 12`, data =
    /// vector for a fixed edge interrupt): every encodable pair round-trips.
    #[test]
    fn msi_message_round_trips(apic in 0u32..=0xFE, vector in 0x10u8..=0xFF) {
        let m = crate::msi_message(apic, vector).unwrap();
        prop_assert_eq!((m.address >> 12) & 0xFF, apic);
        prop_assert_eq!(m.address >> 20, 0xFEE);
        prop_assert_eq!(m.address & 0xFFF, 0);
        prop_assert_eq!(m.data, u32::from(vector));
    }
}

#[test]
fn msix_entry_offsets_stay_inside_the_table() {
    let m = MsixCap { offset: 0x98, table_size: 3, table_bir: 1, table_offset: 0x800, pba_bir: 1, pba_offset: 0xC00 };
    assert_eq!(m.control_offset(), 0x9A);
    assert_eq!(m.entry_offset(0), Some(0x800));
    assert_eq!(m.entry_offset(2), Some(0x820));
    assert_eq!(m.entry_offset(3), None, "past the last entry");
    assert_eq!(m.entry_offset(u16::MAX), None);
}

#[test]
fn msix_control_enable_clears_the_function_mask_and_disable_keeps_the_rest() {
    use crate::{control_with, msix_control::*};
    assert_eq!(control_with(0x0002, true), 0x8002);
    assert_eq!(control_with(FUNCTION_MASK | 0x0009, true), ENABLE | 0x0009, "function mask cleared");
    assert_eq!(control_with(ENABLE | 0x0009, false), 0x0009);
    assert_eq!(control_with(ENABLE | FUNCTION_MASK | 0x7FF, false), FUNCTION_MASK | 0x7FF);
}

#[test]
fn msix_entry_writes_mask_first_and_unmask_last() {
    use crate::{MsiMessage, entry_writes, mask_write, msix_entry::*};
    let msg = MsiMessage { address: 0xFEE0_2000, data: 0x32 };
    let w = entry_writes(0x810, msg, 0);
    // PCI 3.0 6.8.2.9: address and data change only while the entry is masked.
    assert_eq!(w[0], (0x810 + VECTOR_CONTROL, MASKED));
    assert_eq!(w[4], (0x810 + VECTOR_CONTROL, 0));
    let mut middle = w[1..4].to_vec();
    middle.sort();
    assert_eq!(middle, [(0x810 + ADDR_LO, 0xFEE0_2000), (0x810 + ADDR_HI, 0), (0x810 + DATA, 0x32)]);
    assert!(w.iter().all(|&(off, _)| (0x810..0x820).contains(&off) && off % 4 == 0), "inside the entry, aligned");
    assert_eq!(mask_write(0x810, 0), (0x81C, 1));
}

/// PCI 3.0 6.8.2.9: the vector control's bits 31:1 are reserved ("software must preserve"); masking and unmasking
/// change bit 0 only, whatever the entry held before (masked or not).
#[test]
fn msix_vector_control_writes_keep_the_reserved_bits() {
    use crate::{MsiMessage, entry_writes, mask_write, msix_entry::*};
    let msg = MsiMessage { address: 0xFEE0_2000, data: 0x32 };
    for current in [0, 1, 0xFFFF_FFFE, 0xFFFF_FFFF, 0x8000_0000, 0x1234_5679] {
        let reserved = current & !MASKED;
        let w = entry_writes(0x810, msg, current);
        assert_eq!(w[0], (0x810 + VECTOR_CONTROL, reserved | MASKED), "mask of {current:#x}");
        assert_eq!(w[4], (0x810 + VECTOR_CONTROL, reserved), "unmask of {current:#x}");
        assert_eq!(mask_write(0x810, current), (0x81C, reserved | MASKED));
    }
}

proptest! {
    /// Hardening (test-engineer, 4.3c): every APIC ID MSI cannot name without interrupt remapping (the broadcast 0xFF
    /// and every x2APIC ID past 8 bits) and every reserved vector is refused for any partner value: a pair on such a
    /// core stays polled instead of sending an interrupt to the wrong LAPIC (or to all of them).
    #[test]
    fn msi_message_refuses_every_unnameable_apic_id_and_reserved_vector(
        apic in 0xFFu32..=u32::MAX,
        ok_apic in 0u32..=0xFE,
        vector in any::<u8>(),
        low in 0u8..0x10,
    ) {
        prop_assert_eq!(crate::msi_message(apic, vector), None);
        prop_assert_eq!(crate::msi_message(ok_apic, low), None);
    }
}

/// Hardening (test-engineer, 4.3c): the last entry of the largest table (2048 entries) is in range, the one after it
/// is not, and the offset arithmetic does not wrap for a table at the top of a 32-bit BAR offset.
#[test]
fn msix_entry_offsets_at_the_largest_table_and_highest_offset() {
    let m =
        MsixCap { offset: 0x40, table_size: 2048, table_bir: 0, table_offset: 0xFFFF_8000, pba_bir: 0, pba_offset: 0 };
    assert_eq!(m.entry_offset(0), Some(0xFFFF_8000));
    assert_eq!(m.entry_offset(2047), Some(0xFFFF_8000 + 2047 * 16));
    assert_eq!(m.entry_offset(2048), None);
    let w = crate::entry_writes(m.entry_offset(2047).unwrap(), crate::msi_message(0xFE, 0xFF).unwrap(), 0);
    assert!(w.iter().all(|&(off, _)| (0xFFFF_8000 + 2047 * 16..0xFFFF_8000 + 2048 * 16).contains(&off)));
}
