# SifrDB architecture

> Living document. It describes what has been **decided** (see [decisions/](decisions/)) and what is **built** today.
> Progress is tracked in [roadmap.md](roadmap.md).

## Overview

SifrDB is a single bootable image: kernel and database in one address space, running in a VM. There is no userspace
and there are no syscalls. Phase 1 is a Redis-compatible key-value store; Phase 2 adds relational SQL
([ADR 0001](decisions/0001-product-redis-compatible-kv-first.md)).

```
+------------------------------------------------------------------+
|                       SifrDB image (ring 0)                      |
|                                                                  |
|  core 0          core 1          ...          core N-1           |
|  +-----------+   +-----------+                +-----------+      |
|  | RESP      |   | RESP      |                | RESP      |      |
|  | shard KV  |<->| shard KV  |<-- SPSC rings ->| shard KV  |      |
|  | memtable  |   | memtable  |                | memtable  |      |
|  | WAL + LSM |   | WAL + LSM |                | WAL + LSM |      |
|  | smoltcp   |   | smoltcp   |                | smoltcp   |      |
|  | reactor   |   | reactor   |                | reactor   |      |
|  +--+-----+--+   +--+-----+--+                +--+-----+--+      |
|     |     |         |     |                      |     |         |
|  net q0 nvme q0  net q1 nvme q1              net qN  nvme qN     |
+------------------------------------------------------------------+
|              VM (QEMU/KVM, UEFI via OVMF, q35)                   |
+------------------------------------------------------------------+
```

## Layers

### Boot and arch
UEFI boot through `bootloader` 0.11 (OVMF in QEMU). Target `x86_64-unknown-none`. Built today: serial logging, ACPI
(MADT, FADT) parsing, CPU map, GDT/TSS, IDT, LAPIC, GS-based per-CPU data and the clock on the boot CPU, and AP
startup (roadmap 1.2): INIT-SIPI-SIPI one AP at a time into a real mode → long mode trampoline copied to a reserved page
below 0xA0000, which switches modes on small transition page tables (below 4 GiB, sharing the kernel's mappings plus an
identity map of the trampoline page) and calls Rust on the AP's own guarded stack. Per-core init on every AP (roadmap
1.3): the same `per_cpu_init` as the BSP (IDT, LAPIC, GDT/TSS with guarded IST stacks, GS → its own `PerCPU`), a
"core ready" barrier over per-AP status words (`Ready` / `Failed(message)`), and a TSC warp check across all cores.
Ready APs sleep in `hlt` with interrupts on and run cross-core calls (`smp::call::run_on` / `run_on_all`: a
two-cache-line slot per (target, caller) pair, no lock or allocation, a wakeup IPI on `CALL_VECTOR`; a waiting AP
keeps serving, so mutual calls complete), for bring-up, control and tests; messages go over the ring mesh (below).

The clock (`kernel/src/time/`, arithmetic in `crates/timeconv`): the TSC is the time base. Its frequency comes from the
hypervisor leaf 0x40000010 (only for KVM, VMware and QEMU/TCG signatures), else CPUID 0x15, else a calibration against
the ACPI PM timer, and is turned into precomputed mul/shift scales, so `now()` (nanoseconds since `time::init`) is
`lfence; rdtsc`, a 128-bit multiply and a shift, with no division or lock. The LAPIC timer frequency is calibrated
against the TSC once (it is platform-wide). Each core's LAPIC mode (x2APIC MSRs or xAPIC MMIO) is decided once in
`per_cpu_init` and stored in `PerCPU`, so EOI is one GS load plus one WRMSR or MMIO write; the mutable LAPIC state
(one-shot arming: TSC-deadline when available, else a count; self-IPIs; ICR writes) sits in an `UnsafeCell` reached only
through the `unsafe` `per_cpu::with_local_apic`, which runs a closure with interrupts off on the current core.

### Memory
Built today: a physical-memory offset mapping, LLFree frame allocator (4 KiB and 2 MiB frames, a reservation per core),
and a per-core heap (`crates/heap`, roadmap 7.1b: size classes up to 64 KiB in 2 MiB chunks each owned by one core, no
locks, lock-free remote frees; larger blocks are LLFree page runs, up to 64 MiB, with runs of 64 KiB to 1 MiB kept in
a per-core run cache of up to 2 MiB). Kernel
stacks (`memory/vmm.rs`) live in the first empty higher-half level-4 entry (one of entries 256..512, 512 GiB, claimed at
boot): bump-allocated, 4 KiB pages from LLFree mapped RW + NX, each with an unmapped 4 KiB guard page below it (AP
stacks 128 KiB, IST stacks 16 KiB). Low memory: before LLFree receives the rest, the boot allocator reserves the AP
trampoline page (the lowest free page below 0xA0000, never page 0) and four transition page-table frames (the highest
free pages below 4 GiB). Device MMIO (`vmm::map_mmio`, roadmap 3.1) lives in the upper half of the same level-4 entry:
uncached (PCD | PWT, PAT entry 3, checked to be UC at boot), NX, 2 MiB pages where the range allows, never through the
write-back physical-memory window; ECAM, BARs and the xAPIC page use it.

DMA memory (`kernel/src/memory/dma/`, pool logic in `crates/pool`, package `dma-pool`, roadmap 3.2): x86 DMA is
cache-coherent, so device memory is write-back RAM from LLFree reached through the window (never the heap).
`DmaRegion` (rings, queues; cold path): one contiguous LLFree block, rounded to 4 KiB (the block is a power of two),
4 KiB or 2 MiB aligned, zeroed, freed on drop, typed views for `DmaPod` types. `DmaBuf` (packets, blocks; hot path):
per-core pools of two size classes, 2 KiB packets and 4 KiB blocks, carved from 2 MiB chunks (each buffer aligned to
its size, so none crosses a page), chunks taken on demand up to a per-core cap (8 chunks = 16 MiB of packets, 12 = 24
MiB of blocks) and never returned. Each core's metadata (LIFO free stacks, chunk tables, remote-free links, debug
lifecycle states; ~127 KiB) is one zeroed LLFree block allocated by that core at init, reached through `PerCPU.dma`; the
remote-written parts sit on their own 128-byte blocks. Owner alloc/free: a pop/push, no atomics, no heap, no locks (~2.2
ns per pair, KVM release). A buffer dropped on another core goes back through the owner's lock-free stack (one CAS, no
ABA: push-only, the owner takes the whole stack in one swap when its own stack runs dry). `into_raw`/`unsafe from_raw`
lend a buffer to a device as (phys, `BufId`: core, class, index in a `u32`). Planned: per-core arenas for the heap
(7.1).

### Concurrency
Seastar-style shared-nothing ([ADR 0005](decisions/0005-concurrency-shared-nothing-seastar-style.md)). Each core owns a
key-hash shard and runs a polling reactor; requests are forwarded between cores over lock-free SPSC rings. Built today:
the ring itself (`crates/ring`, package `spsc-ring`, roadmap 2.1): `Ring<T, N>` with `N` slots inline (power of two), no
allocation or lock; `split` hands out the one `Producer` and one `Consumer` (`Send`, not `Clone`/`Sync`). The
free-running `tail` and `head` each sit alone on a 128-byte block (the adjacent-line prefetcher's unit), and the slots
start right after them on a 128-byte boundary; each handle keeps its own index and a cached copy of the other side's, so
an operation for `k` items reads the other side's line only when the cache shows fewer than `min(k, N)`. Batch
operations (`push_slice`, `push_iter`, `pop_slice`, `pop_batch`, `consume`) reload at most once and publish the index
once. Each core keeps its handles in its own memory. Release stores of an index pair with the other side's Acquire loads
(crate docs). Checked with unit tests, proptest against a `VecDeque`, loom (exhaustive) and miri.

The ring mesh (`kernel/src/mesh/`, roadmap 2.2): one `Ring<Message, 256>` for every ordered pair of cores, built by
`mesh::init` after `smp::init`. `Message` is one 64-byte line (`kind`, `flags`, `tag`, six `u64` of payload; the source
is the ring it came on). A receiving core's `N − 1` inbound rings are one power-of-two block from LLFree (64 KiB at 4
cores, 1 MiB at 64, 4 MiB for 128–253 cores, 8 MiB up to 256; not the heap), allocated by that core (its LLFree
reservation, so core-local memory); total `N · (N − 1) · (256 + 64 · 256)` bytes (≈ 195 KiB at 4 cores, ≈ 64 MiB at 64).
Each core's `N − 1` producers and `N − 1` consumers live in a 128-byte-aligned handle set it allocated itself and
reaches through `PerCPU.mesh` (one GS-relative load); producers are staged by the receiver at setup and moved into the
sender's own set, so each set is only written by its owner. `mesh::send(dst, msg) -> Result<(), SendError>` (`Full` /
`NoSuchCore` / `NotReady`, message handed back), `send_batch(dst, &[Message]) -> Result<usize, BatchError>` and
`poll(max, |src, msg|)` (round-robin over the inbound rings from the one after the last served, one index publish per
ring batch, so a flooding source can't starve another) take no lock and allocate nothing; they are not reentrant and not
for interrupt handlers, but a `poll` callback may `send`. A nested `poll` panics in debug builds and returns 0 in
release, and a core inside `poll` does not serve `run_on` calls while it waits, so no call can nest a `poll`. `run_on`
stays for boot and control. Measured (KVM, 4 vCPUs, two APs, release): round trip median 90 ns / p99 130 ns and ~208 M
msgs/s one-way in batches of 32 (debug ~270 ns, ~76 M msgs/s).

The reactor (`kernel/src/reactor/`, executor logic in `crates/exec`, roadmap 2.3): every core has one `Reactor` in its
own memory (reached through `PerCPU.reactor`): an allocation-free executor (futures inline in 256 fixed 512-byte
slots, FIFO ready queue, wakers are a `(core, slot, generation)` word, so a stale waker is a no-op; local wakes use no
atomics, remote wakes set bits in the owner's lock-free inbox), a timer heap, a pending-request table and a
deferred-reply queue (≈ 171 KiB per core). A pass serves `run_on` calls, polls one mesh batch (messages go to a
static `kind → fn` handler table or complete a pending request by tag), fires due timers and polls at most 64 tasks,
then rings the doorbells it owes: sends and remote wakes inside a pass only mark the destination, and the pass ends
with one fence and one load of each marked core's sleep flag (an IPI only to a core that announced a sleep, so a busy
core never gets one). A source's ring is read only while the replies fit the ring back (or the deferred queue), so a
peer that stops reading stalls only its own traffic. After 100 µs idle a core sleeps: `cli`, announce on its sleep
flag (full fence), re-check every input it would read, arm the LAPIC one-shot for the next timer, `sti; hlt`. APs
live in the loop; the BSP runs it inside `block_on`. API: `spawn`, `spawn_on`, `request(dst, msg).await`, `sleep`,
`timeout`, `block_on`. Measured (KVM release): request/response median ~160 ns, ~30 M req/s with 32 tasks
pipelining. A core that owns a device installs it as its `DevicePoll` (`set_device_poll`, roadmap 4.2): the loop
polls it once per pass, after the tasks and inside the batched part, and that core busy-polls instead of sleeping
(ADR 0003); cores without a device are unchanged (one `Cell` load per pass).

A command over keys of several cores runs as one part per owner core. Reads (EXISTS, MGET) send every part at once: each
is atomic on its core, the whole may straddle a multi-key write. Writes (DEL, MSET, MSETNX, FLUSHALL) visit the cores in
ascending order and hold their keys until every part is durable
([ADR 0012](decisions/0012-multi-key-writes-isolated-per-key.md)).

### Drivers
PCIe through ECAM (ACPI MCFG). Built today (roadmap 3.1, logic in `crates/pci`, kernel side in `kernel/src/pci/`):
the BSP maps each MCFG region's window uncached (MCFG's base is bus 0's address, also for regions starting at a
higher bus), walks it from its first bus following PCI-to-PCI bridges, and probes every function once (header, BAR
sizing with decode off, MSI-X and virtio capabilities) into a read-only `'static` device table, before the APs start.
Drivers take a `&'static Device`, map BARs with `map_bar` (UC, mapped once), use `Mmio::reg` handles (checked once,
then one volatile access) on the hot path, enable memory decode, and bus mastering through an `unsafe` call (no
IOMMU); configuration space is read-only except through an `unsafe` escape hatch. QEMU VMs get an NVMe controller
behind a PCIe root port (bus 1) and a modern-only virtio-net device. Planned: NVMe with
an I/O queue pair per core, and modern virtio-net with a queue pair per core. Polled, with no interrupts on the hot
path ([ADR 0003](decisions/0003-devices-nvme-and-virtio-net-polled.md)).

virtio-net (roadmap 4.1; logic in `crates/virtio`, package `virtio-core`; driver in `kernel/src/drivers/virtio_net/`):
`virtio_net::init` (lazy, not at boot) runs the virtio 1.2 3.1.1 sequence on the first 1af4:1041 function
(features `VERSION_1 | MAC | STATUS` only, no MSI-X vectors, `avail.flags = NO_INTERRUPT`) and returns the only
`VirtioNet` (a second `init` is refused until it is dropped; drop resets the device, then frees). Its `QueuePair`
(one receive and one transmit split queue of 256, `&mut self`, `Send`, not `Sync`: one owner core) moves frames in
`DmaBuf`s without copying: receive buffers are lent (`into_raw`) and come back as `RxFrame`s that free their buffer on
drop on any core; `TxFrame` is built in place, `send` queues it, `flush` publishes a batch with one index store and
at most one notification. Rings live in one zeroed `DmaRegion` per queue, touched only through raw pointers (atomic
indices, volatile entries); every used entry is validated (id outstanding, length within the buffer, index not past
what was published) before a buffer is rebuilt.

### Network and protocol
smoltcp 0.14, one instance per core ([ADR 0004](decisions/0004-network-stack-smoltcp.md); `kernel/src/net/`, roadmap
4.2; Ethernet, IPv4 and TCP only, no `alloc`). `net::device::NetDevice` is the smoltcp `Device` over a virtio-net
`QueuePair`, zero copy: a receive token owns the `RxFrame` and lends smoltcp the frame inside the DMA buffer; a
transmit token exists only while a transmit descriptor is free, and its `consume` builds the frame in a pool `TxFrame`
and queues it; one `flush` per pass publishes the batch (one notification at most). Checksums in software, MTU 1514.
`net::Stack` holds the device, the `Interface` (10.0.2.15/24, default route 10.0.2.2, seed from RDRAND, time from the
TSC clock in µs) and a fixed `SocketSet` of 8 sockets with 64 KiB receive and transmit buffers each, in per-core memory
allocated once and reused (no allocation after that). `Stack::poll` is one bounded pass: up to 64 received frames
through smoltcp, the app's socket handlers, egress (at most 64 rounds, only when something happened or smoltcp's
`poll_at` or the app's own deadline is due), one flush. Sockets are only lent (`App::poll` and `Stack::with_sockets`
get a `SocketSet<'_>` of a lifetime they cannot name), so no socket outlives the stack whose per-core buffers it
borrows. `net::Served` plugs a stack and its app into the reactor as the core's `DevicePoll`. The kernel's normal boot
(`main.rs`) serves a TCP echo server on port 7 from the BSP (`net::echo`: 6 listening sockets, Nagle and delayed ACKs
off, keep-alive 15 s, timeout 60 s, a connection with bytes waiting that moves none for 60 s is reset, sockets listen
again after any close; once idle it prints its counters and the guest's time per pass with input), tested from the
host by `cargo xtask e2e` through a `hostfwd` port. Planned: RESP2/RESP3 with the core string commands (4.4, 4.5), a
queue pair and stack per core (4.3).

### Storage engine
A per-core WAL with group commit, and an LSM tree: skiplist memtable, SSTables with bloom filters, manifest, leveled
compaction ([ADR 0002](decisions/0002-storage-per-core-wal-and-lsm.md)). No filesystem: each core owns an LBA range,
split into a header, a manifest of two halves, a circular log and a table area of extents; memory holds only the
recent writes, older data lives in the tables ([ADR 0010](decisions/0010-lsm-data-model-and-range-layout.md);
`crates/lsm`: layout, manifest, extents, flush, reads and recovery as I/O-free step machines).

## Code layout (target after roadmap M0)

| Path | What |
|---|---|
| `kernel/` | the bootable kernel (`x86_64-unknown-none`): lib `sifrdb_kernel` (`src/lib.rs`) + thin bin (`src/main.rs`); in-QEMU tests as `#[test_case]` in modules and `tests/*.rs` (`harness = false`) |
| `xtask/` | host build, run, test, E2E and benchmark driver ([ADR 0008](decisions/0008-build-tooling-xtask.md)) |
| `crates/*` | host-tested no_std: `timeconv`, `ring`, `exec`, `pci`, `pool`, `virtio`, `resp`, `wal`, `lsm`, `shard` and more (CLAUDE.md has the list) |
| `fuzz/` | cargo-fuzz targets for the decoders of the host crates (ADR 0006 layer 4; own workspace, run by `cargo xtask fuzz` and briefly in `ci`), with a committed seed corpus |
| `bench/` | benchmark baseline ([ADR 0007](decisions/0007-performance-target.md)) |

## Decisions index

| ADR | Title | Status |
|-----|-------|--------|
| [0001](decisions/0001-product-redis-compatible-kv-first.md) | Redis-compatible KV first, SQL later | accepted |
| [0002](decisions/0002-storage-per-core-wal-and-lsm.md) | Per-core WAL + LSM tree | accepted |
| [0003](decisions/0003-devices-nvme-and-virtio-net-polled.md) | NVMe + virtio-net, polled | accepted |
| [0004](decisions/0004-network-stack-smoltcp.md) | smoltcp per core | accepted |
| [0005](decisions/0005-concurrency-shared-nothing-seastar-style.md) | Seastar-style shared-nothing | accepted |
| [0006](decisions/0006-testing-strategy.md) | Testing strategy | accepted |
| [0007](decisions/0007-performance-target.md) | Beat Redis on the same VM shape | accepted |
| [0008](decisions/0008-build-tooling-xtask.md) | cargo xtask, local only | accepted |
| [0009](decisions/0009-adaptive-idle-interrupts-while-idle.md) | Device interrupts only while a core is idle | accepted |
| [0010](decisions/0010-lsm-data-model-and-range-layout.md) | LSM data model and range layout | accepted |
