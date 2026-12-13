//! Finding the functions present on a range of buses.
//!
//! Two strategies over the same [`ConfigAccess`]:
//!
//! - [`walk`]: from a root bus, scan its 32 devices and follow every PCI-to-PCI bridge's secondary bus (as the firmware
//!   programmed it), like Linux. Touches only buses that exist: 32 vendor-ID reads on QEMU q35 without bridges.
//! - [`scan_buses`]: probe every device of every bus in a range (8192 reads for 256 buses). Finds functions behind
//!   bridges the firmware left unprogrammed, at a much higher cost (each ECAM read is a VM exit).

use crate::{Bdf, BridgeBuses, ConfigSpace, Function, NO_VENDOR, header_type, probe, reg};

/// Configuration access to a range of buses (one ECAM region).
pub trait ConfigAccess {
    type Function: ConfigSpace;

    /// Whether `bus` is one this access covers.
    fn contains_bus(&self, bus: u8) -> bool;

    /// The configuration space of `bdf`, or `None` if its bus is outside what this access covers.
    fn function(&self, bdf: Bdf) -> Option<Self::Function>;
}

/// Calls `found` for every present function of device `device` on `bus` (function 0 first; functions 1..8 only if
/// function 0 is multifunction). Returns the secondary buses of the bridges it found, through `bridge`.
fn scan_device<A: ConfigAccess>(
    access: &A,
    bus: u8,
    device: u8,
    found: &mut impl FnMut(Bdf, &A::Function),
    bridge: &mut impl FnMut(u8),
) {
    let mut functions = 1;
    let mut function = 0;
    while function < functions {
        let Some(bdf) = Bdf::new(bus, device, function) else { return };
        let Some(cfg) = access.function(bdf) else { return };
        // A vendor-ID read alone answers "present?"; the header is read only for present functions.
        if cfg.read_u16(reg::VENDOR_ID) != NO_VENDOR {
            let raw_type = cfg.read_u8(reg::HEADER_TYPE);
            if function == 0 && raw_type & 0x80 != 0 {
                functions = 8;
            }
            if raw_type & 0x7F == header_type::PCI_BRIDGE {
                bridge(BridgeBuses::read(&cfg).secondary);
            }
            found(bdf, &cfg);
        } else if function == 0 {
            // No function 0: the device is absent (functions 1..8 are only legal next to a function 0).
            return;
        }
        function += 1;
    }
}

/// Every function on every bus in `buses` (bus order, then device, then function), whether or not a bridge leads to
/// it. Buses outside `access` are skipped.
pub fn scan_buses<A: ConfigAccess>(
    access: &A,
    buses: core::ops::RangeInclusive<u8>,
    mut found: impl FnMut(Bdf, &A::Function),
) {
    for bus in buses {
        for device in 0..32 {
            scan_device(access, bus, device, &mut found, &mut |_| {});
        }
    }
}

/// Every function reachable from `root_bus` through PCI-to-PCI bridges, in breadth-first order (each bus's devices in
/// order, then the buses behind its bridges). A bridge whose secondary bus is 0, outside `access`, or already scanned
/// (a misprogrammed or cyclic topology) is not followed, so every bus is scanned at most once.
///
/// Returns the number of buses scanned.
pub fn walk<A: ConfigAccess>(access: &A, root_bus: u8, mut found: impl FnMut(Bdf, &A::Function)) -> usize {
    // At most 256 buses, each queued at most once.
    let mut queue = [0u8; 256];
    let mut visited = [0u64; 4];
    let (mut head, mut tail) = (0usize, 0usize);
    if !access.contains_bus(root_bus) {
        return 0;
    }
    mark(root_bus, &mut visited);
    queue[tail] = root_bus;
    tail += 1;
    while head < tail {
        let bus = queue[head];
        head += 1;
        for device in 0..32 {
            scan_device(access, bus, device, &mut found, &mut |secondary| {
                if secondary != 0 && access.contains_bus(secondary) && mark(secondary, &mut visited) {
                    queue[tail] = secondary;
                    tail += 1;
                }
            });
        }
    }
    head
}

/// Sets `bus` in the bitmap; whether it was clear.
fn mark(bus: u8, visited: &mut [u64; 4]) -> bool {
    let (word, bit) = (usize::from(bus) / 64, 1u64 << (bus % 64));
    let new = visited[word] & bit == 0;
    visited[word] |= bit;
    new
}

/// What [`probe_all`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Enumerated {
    /// Functions probed and handed to `add`.
    pub functions: usize,
    /// Buses scanned.
    pub buses: usize,
}

/// [`probe_all`] found more functions than `room`: the first `room` were added, the rest were not probed (their BARs
/// were not touched).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableFull {
    pub added: usize,
    /// Present functions beyond `room`.
    pub skipped: usize,
}

/// Walks `access` from `root_bus` ([`walk`]) and [`probe`]s every function found, handing each to `add` with its
/// configuration access, as long as fewer than `room` were added. `Err` if more functions exist than `room` (the
/// caller treats its table as incomplete). The boot-time command register is `Function::header.command` (read before
/// the BARs are sized).
pub fn probe_all<A: ConfigAccess>(
    access: &A,
    root_bus: u8,
    room: usize,
    mut add: impl FnMut(&A::Function, Function),
) -> Result<Enumerated, TableFull> {
    let (mut added, mut skipped) = (0, 0);
    let buses = walk(access, root_bus, |bdf, cfg| {
        if added == room {
            skipped += 1;
            return;
        }
        // `walk` only reports functions whose vendor ID answered, so `probe` finds one.
        if let Some(function) = probe(cfg, bdf) {
            add(cfg, function);
            added += 1;
        }
    });
    if skipped > 0 { Err(TableFull { added, skipped }) } else { Ok(Enumerated { functions: added, buses }) }
}
