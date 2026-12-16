# SifrDB roadmap

Tasks run **one at a time** through the loop in [CLAUDE.md](../CLAUDE.md#task-loop). A task is done when every
acceptance criterion holds, `cargo xtask ci` is green (before 0.4 exists: the validation commands listed in the task),
code-reviewer reports no blockers, and the task has its commit on `main`. Tick the box in the same commit.

Legend: `[ ]` todo, `[~]` in progress, `[x]` done. **Tests** lists what the task must add.
Notes of finished tasks (design, measurements, follow-ups) are in [history.md](history.md).

## M0 Foundation (complete)

- [x] **0.1 Workspace and xtask skeleton**: [notes](history.md#01-workspace-and-xtask-skeleton)
- [x] **0.2 In-QEMU test harness**: [notes](history.md#02-in-qemu-test-harness)
- [x] **0.3 First kernel tests**: [notes](history.md#03-first-kernel-tests)
- [x] **0.4 `cargo xtask ci` and cleanup**: [notes](history.md#04-cargo-xtask-ci-and-cleanup)
- [x] **Tooling: faster validation loop**: [notes](history.md#tooling-faster-validation-loop)

## M1 Time and SMP

- [x] **1.1 Clock**: [notes](history.md#11-clock)
- [x] **1.2 AP trampoline**: [notes](history.md#12-ap-trampoline)
- [x] **1.3 Per-core init on APs**: [notes](history.md#13-per-core-init-on-aps)

## M2 Per-core runtime

- [x] **2.1 `crates/ring`**: [notes](history.md#21-cratesring)
- [x] **2.2 Ring mesh**: [notes](history.md#22-ring-mesh)
- [x] **2.3 Reactor**: [notes](history.md#23-reactor)

## M3 PCI and memory for DMA

- [x] **3.1 PCIe**: [notes](history.md#31-pcie)
- [x] **3.2 DMA memory**: [notes](history.md#32-dma-memory)

## M4 Network and first end-to-end

- [x] **4.1 virtio-net init (single queue)**: [notes](history.md#41-virtio-net-init-single-queue)
- [x] **4.2 smoltcp adapter + TCP echo**: [notes](history.md#42-smoltcp-adapter--tcp-echo)
- [x] **4.4 `crates/resp`**: [notes](history.md#44-cratesresp)
- [x] **4.5 In-memory KV + commands**: [notes](history.md#45-in-memory-kv--commands)
- [x] **4.6 Benchmark setup**: [notes](history.md#46-benchmark-setup)
- [x] **4.3a Tap networking, single queue**: [notes](history.md#43a-tap-networking-single-queue)
- [x] **4.3b Multiqueue**: [notes](history.md#43b-multiqueue)
- [ ] **4.3c Adaptive idle**: idle cores stop busy-polling: spin briefly after the last work, then enable the RX
  queue's interrupt (MSI-X) and `hlt`; polled again on wake. Needs an ADR next to 0003 (interrupts only while idle).
  Tests: no lost wake-up, wake latency, throughput over tap back above single queue; re-baseline.

## M5 NVMe

- [ ] **5.1 Controller init**: reset/enable, admin queue, Identify controller and namespace. Tests: QEMU
  `-device nvme`, Identify fields.
- [ ] **5.2 Per-core I/O queues**: one SQ/CQ pair per core, polled reads and writes, a block-device trait, an LBA range
  per core. Tests: write/read-back patterns from every core at once.

## M6 WAL and durability

- [ ] **6.1 `crates/wal`**: record format (CRC32C, LSN), group commit writer, recovery. Tests: host unit, torn-write
  and corruption cases, fuzz the decoder.
- [ ] **6.2 WAL in the kernel**: a WAL per core on NVMe, wired into SET/DEL; acknowledge after the write is durable.
  Tests: QEMU, plus E2E restart keeps the data.
- [ ] **6.3 Crash tests**: kill QEMU during writes, reboot, verify that nothing acknowledged was lost. Tests: E2E crash
  loop.

## M7 LSM engine

- [ ] **7.1 Memtable**: ordered skiplist per core, allocated from an arena. Tests: host unit, proptest against
  `BTreeMap`.
- [ ] **7.2 SSTable**: data blocks, block index, bloom filter. Tests: host unit, fuzz the decoders.
- [ ] **7.3 Flush, manifest and recovery** (WAL + manifest). Tests: recovery after a crash at each step.
- [ ] **7.4 Compaction and block cache**: leveled compaction. Tests: proptest model check of the whole engine against
  `BTreeMap`, space amplification bounds.

## M8 Completing the string commands

- [ ] TTL/expiry (lazy + active), full SET options, HELLO/RESP3, cross-shard MGET/MSET, COMMAND, INFO. Tests: E2E
  compatibility suite.

## M9 Performance

- [ ] Profiling, zero-copy paths, huge pages everywhere, batch size tuning. Goal: beat the Redis baseline on
  throughput and p99 ([ADR 0007](decisions/0007-performance-target.md)).

## Later

- More Redis data types: hash, list, set.
- Phase 2: relational SQL layer.
