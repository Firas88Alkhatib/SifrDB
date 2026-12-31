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
- [x] **4.4 `crates/resp`**: [notes](history.md#44-cratesresp) (its cargo-fuzz target came in 7.2b)
- [x] **4.5 In-memory KV + commands**: [notes](history.md#45-in-memory-kv--commands)
- [x] **4.6 Benchmark setup**: [notes](history.md#46-benchmark-setup)
- [x] **4.3a Tap networking, single queue**: [notes](history.md#43a-tap-networking-single-queue)
- [x] **4.3b Multiqueue**: [notes](history.md#43b-multiqueue)
- [x] **4.3c Adaptive idle**: [notes](history.md#43c-adaptive-idle)

## M5 NVMe

- [x] **5.1 Controller init**: [notes](history.md#51-controller-init)
- [x] **5.2 Per-core I/O queues**: [notes](history.md#52-per-core-io-queues)

## M6 WAL and durability

- [x] **6.1 `crates/wal`**: [notes](history.md#61-crateswal) (cargo-fuzz targets for the superblock and recovery
  came in 7.2b)
- [x] **6.2 WAL in the kernel**: [notes](history.md#62-wal-in-the-kernel)
- [x] **6.3 Crash tests**: [notes](history.md#63-crash-tests)

## M7 LSM engine

- [x] **7.1 Memtable**: [notes](history.md#71-memtable)
- [x] **7.1b Kernel heap per core**: [notes](history.md#71b-kernel-heap-per-core)
- [x] **7.2 SSTable**: [notes](history.md#72-sstable) (cargo-fuzz targets in 7.2b)
- [x] **7.2b Fuzzing**: [notes](history.md#72b-fuzzing)
- [x] **7.3a `crates/lsm`**: [notes](history.md#73a-crateslsm) (layout, manifest, flush and recovery logic, host only)
- [x] **7.3b-i Store as memtable**: [notes](history.md#73b-i-store-as-memtable) (host logic in `crates/kv`)
- [x] **7.3b-ii LSM in the kernel**: [notes](history.md#73b-ii-lsm-in-the-kernel)
- [x] **7.4a Compaction and block cache logic**: [notes](history.md#74a-compaction-and-block-cache-logic) (host, `crates/lsm`)
- [x] **7.4b-i Compaction and block cache in the kernel**: [notes](history.md#74b-i-compaction-and-block-cache-in-the-kernel)
- [x] **7.4b-ii Durable path benchmark**: [notes](history.md#74b-ii-durable-path-benchmark) (7.4b-iii, block cache
  speed-ups, dropped: the table path was not the bottleneck; a follow-up in the notes)
- [x] **7.5a Durable path diagnosis**: [notes](history.md#75a-durable-path-diagnosis)
- [x] **7.5b Shared log flush**: [notes](history.md#75b-shared-log-flush) ([ADR 0011](decisions/0011-shared-log-flush.md)); M7 done

## M8 Completing the string commands

- [x] **8.1a Holds across cores** ([ADR 0012](decisions/0012-multi-key-writes-isolated-per-key.md)), [notes](history.md#81a-holds-across-cores): the sequencer
  and its jobs with the log off too, holds that outlive a request (a budget of their own, reserved before any change,
  a one-way release), parts tracking more than four keys, FLUSHALL walking the cores in order; multi-key DEL on the
  walk.
- [x] **8.1b MSET, MSETNX** ([notes](history.md#81b-mset-msetnx)) on the walk of 8.1a: one log record per core's part, atomic on that core (MSETNX: a check
  pass, then an apply pass by the jobs that hold the keys).
- [x] **8.1c MGET** ([notes](history.md#81c-mget)): a part per core at once, values gathered in key order (copied if small, else lent), table reads
  that keep each key's value.
- [x] **8.1d Fair table reads** ([notes](history.md#81d-fair-table-reads)): four more readers per core that take only
  one-key reads, so multi-key jobs (MGET, EXISTS, DEL, MSETNX) and scans on the eight general ones cannot hold them up.
- [x] **8.1e Resumable request parsing** ([notes](history.md#81e-resumable-request-parsing)): a request too large for the
  receive ring is parsed on from where it stopped, not again from its start for each argument.
- [x] **8.1f FLUSHALL waits for its log record** ([notes](history.md#81f-flushall-waits-for-its-log-record)): the
  tables are removed only once the FLUSHALL is durable (a crash in between lost data).
- **8.2 Expiry data model** ([ADR 0013](decisions/0013-key-expiry-data-model.md)):
  - [x] **8.2a-i Tables** ([notes](history.md#82a-i-expiry-in-tables); host: `sstable`, `lsm`, superblock version): expiry in table entries, footer and manifest,
    size bounds, expired entries dropped by compaction under the ADR's rule (given by the caller).
  - [x] **8.2a-ii Store** ([notes](history.md#82a-ii-expiry-in-the-store); host: `kv`): expiry in the value header, the `SetEx` and `Expire` records and their replay,
    expired keys absent to every command, expired entries dropped by flush.
  - **8.2b Clock and kernel** (follow-ups for it in the 8.2a-i and 8.2a-ii notes), in five tasks:
    - [x] **8.2b-i Clock** ([notes](history.md#82b-i-clock)): the wall clock at boot (KVM's, else the RTC; logic in
      `crates/timeconv`), the cached time per core, read once per reactor pass, and the commands judging by it
      instead of a constant; E2E compares the guest's clock with the host's.
    - [x] **8.2b-ii Reads** ([notes](history.md#82b-ii-expiry-in-the-kernels-reads)): a table value's expiry
      carried through the kernel's read paths (point reads and the block cache path, MGET's reads, jobs, KEYS),
      judged when the command runs.
    - [x] **8.2b-iii Drops** ([notes](history.md#82b-iii-drops)): flush and compaction drop expired entries under
      ADR 0013's rule (the commands' cached time, no entry in a memtable, no FLUSHALL waiting).
    - [x] **8.2b-iv Cleanup by expiry** ([notes](history.md#82b-iv-cleanup-by-expiry)): a cleanup's worth counts
      expired entries in the kernel, with its baseline kept per table (which tables a shadow-mode cleanup already
      ran against) instead of as a count.
    - [x] **8.2b-v Compactor timer** ([notes](history.md#82b-v-compactor-timer)): a full core's compactor wakes for
      the next expiry that can make a cleanup worth it by time alone; the LAPIC one-shot clamps far deadlines.
- [ ] **8.3 Expiry commands**: SET EX/PX/EXAT/PXAT/KEEPTTL/NX/XX/GET, SETEX/PSETEX, EXPIRE/PEXPIRE/EXPIREAT/PEXPIREAT,
  TTL/PTTL, PERSIST, GETEX; lazy expiry on read.
- [ ] **8.4 Active expiry**: a background sweep per core, as Redis's active expire cycle.
- [ ] **8.5 HELLO/RESP3, COMMAND and INFO** in full (INFO with the WAL, LSM and block cache counters).
- [ ] **8.6 E2E compatibility suite**: the same command scripts against SifrDB and the Redis guest, replies compared.

## M9 Performance

- [ ] Profiling, zero-copy paths, huge pages everywhere, batch size tuning. Goal: beat the Redis baseline on
  throughput and p99 ([ADR 0007](decisions/0007-performance-target.md)).

## Later

- More Redis data types: hash, list, set.
- Phase 2: relational SQL layer.
