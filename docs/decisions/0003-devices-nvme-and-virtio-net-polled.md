# 0003: Devices: NVMe + virtio-net (modern, multiqueue), polled

- Status: accepted; idle behaviour amended by [0009](0009-adaptive-idle-interrupts-while-idle.md)
- Date: 2026-12-10

## Context

The database talks to the NIC and the disk directly. Hot-path I/O should avoid interrupts and locks.

## Options

1. virtio-net + virtio-blk: simplest in QEMU.
2. virtio-net + NVMe: an NVMe queue pair per core, close to real hardware, scales across cores.
3. Interrupt-driven (MSI-X) instead of polling: lower idle CPU use, worse tail latency.

## Decision

NVMe for storage, with one I/O submission/completion queue pair per core. virtio-net 1.x (modern virtio-pci) for the
network, with one queue pair per core (multiqueue). Both are **polled** by each core's reactor; no interrupts on the
hot path. Device discovery goes through PCIe ECAM (ACPI MCFG).

## Consequences

- Needs PCI enumeration, BAR mapping and DMA-able physically contiguous memory (roadmap M3).
- virtio-net multiqueue in QEMU needs a tap device with vhost on the host; QEMU user networking (single queue) is enough
  for correctness E2E tests.
- Polling cores run at 100%; acceptable for a dedicated database VM.
