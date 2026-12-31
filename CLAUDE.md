# SifrDB: guide for Claude

SifrDB is a database unikernel written in Rust. The database **is** the OS: a single bootable image with no userspace,
no syscalls, and one address space, running directly in a VM (QEMU/KVM). It is influenced by the author's earlier OS
project HexSifr (https://github.com/Firas88Alkhatib/Hexsifr).

Phase 1 is a Redis-compatible key-value store; Phase 2 is relational SQL. Architecture:
[docs/architecture.md](docs/architecture.md).
Decisions: [docs/decisions/](docs/decisions/). Progress and next task: [docs/roadmap.md](docs/roadmap.md).

Status: M0–M6 are done (boot, SMP, per-core reactor and ring mesh, PCIe, DMA pools, polled virtio-net, smoltcp TCP
echo, `crates/resp`, a Redis-compatible KV server on port 6379 with per-core stores and cross-core forwarding, checked
with redis-cli in `cargo xtask e2e`, `cargo xtask bench` against a Redis guest, `--net tap`, multiqueue with a stack
per core over tap, adaptive idle (ADR 0009), NVMe with a polled I/O queue pair and an LBA range per core; M6:
`crates/wal` (record format, group commit, recovery), a durable WAL per core on NVMe (replies released once durable,
recovery at boot, `--wal on|off`) and an E2E crash loop); in M7, `crates/memtable` (7.1), our own per-core kernel
heap (`crates/heap`, 7.1b), the SSTable format (`crates/sstable`, 7.2), fuzzing (`fuzz/`, `cargo xtask fuzz`, 7.2b)
`crates/lsm` (layout, manifest, flush, recovery; host only, 7.3a), the store as memtable (`crates/kv`: execution,
freeze, sequencer, merge scan; 7.3b-i) and the LSM in the kernel (flush task per core, WAL reuse, asynchronous table
reads, recovery from manifest + WAL; 7.3b-ii) and the compaction and block cache logic (`crates/lsm`, host only;
7.4a) and the compaction task per core and the block cache in the kernel (7.4b-i) and the durable path benchmark
(`bench --wal on`, 7.4b-ii), the durable path diagnosis (7.5a) and the shared log flush (`crates/flushgroup`, ADR 0011;
7.5b) are done: M7 is complete; in M8, holds across cores for multi-key writes (`kernel/src/kv/jobs.rs`, ADR 0012;
8.1a), MSET, MSETNX (8.1b), MGET (8.1c), fair table reads (8.1d), resumable request parsing (8.1e) and FLUSHALL's
durability fix (8.1f) and expiry in tables and in the store (`crates/sstable`, `crates/lsm`, `crates/kv`, ADR 0013; 8.2a)
and the wall clock with a cached time per core (`kernel/src/time/wall.rs`, `crates/timeconv`; 8.2b-i), a table
value's expiry in the kernel's reads (8.2b-ii), expired entries dropped by flush and compaction (8.2b-iii) and a
cleanup's worth by expiry with its baseline kept per table (`crates/lsm`, 8.2b-iv) and a timer for the compactor of a
full core (8.2b-v) are done; next: roadmap 8.3 (expiry commands).
Per-task details: [docs/history.md](docs/history.md).

## How we work

Claude implements SifrDB (changed on 2026-12-10). Goals: **very optimized** code and **every needed test**.

### Task loop
Each task gets a **tier** in its plan, by risk:
- **High**: `unsafe`, lock-free code, drivers, SMP, memory layout. Full loop below.
- **Medium**: host-crate logic with proptest/fuzz (e.g. RESP, shard routing). Step 3 is one `code-reviewer` that also
  lists missing tests; the implementer writes them in the fix round. No `test-engineer`.
- **Low**: tooling, docs, xtask options. The implementer (or the orchestrator for a few lines) and the orchestrator's
  own check; no reviewer.

1. Take the next unchecked task in [docs/roadmap.md](docs/roadmap.md) (follow-ups naming it: grep
   [docs/history.md](docs/history.md)). Restate its scope, acceptance criteria and tier. Use `spec-researcher` first
   when the task touches hardware or a protocol. List any new crate and why. **Size**: about an hour of work; a plan
   with more than two parts (e.g. a new task per core, a policy change and a test harness) is split into roadmap
   tasks first.
   **Design check** (high tier, and any task that changes a policy or an on-disk/crash-consistency rule): before any
   code the orchestrator writes a short design (invariants; behavior when full, under a crash, with concurrent work;
   who wakes each wait) and has it checked by the author, or by `code-reviewer` (design only) when the author
   already approved the direction; problems found here cost no implementation round.
2. `kernel-implementer`: tests first, then the code; never the full `ci`. **Test budget** while iterating:
   `cargo xtask check` and `qemu-test --filter <the task's tests>`; release QEMU tests, `e2e` and short crash loops
   once at the end of each round; long crash loops and repeated runs only in `validator` or `ci`.
3. In parallel (high tier): `test-engineer` (criteria coverage, edge cases, races, at most 8 mutation checks; test code
   only) and `code-reviewer`. Code bugs and review blockers go back to step 2 in one fix round; weak or missing tests
   to `test-engineer`. Small fixes get the orchestrator's own check instead of a second review. A finding of a new,
   recurring kind is added to [docs/review-checklist.md](docs/review-checklist.md).
4. The orchestrator runs `cargo xtask ci` once, before the commit; it must exit 0 (loom/miri run only for changed
   crates; `ci --full` at the end of every milestone and whenever unsure). `validator` only for timing, SMP or
   concurrency (repeated runs, TCG). After 3 failed fix attempts, stop and ask the author.
5. `perf-analyst` for tasks that touch the hot path (M4 on).
6. One commit for the task, directly on `main`, with the roadmap box ticked and the task's notes added to
   [docs/history.md](docs/history.md) (short: design, numbers, follow-ups; about a third of a page, not a full test
   list); the roadmap line links to them. Report to the author, then
   **wait for the go-ahead** before starting the next task.

Agent reports stay short (implementer and test-engineer under 300 words, reviewer under 500, file:line, no restating
the brief); briefs to agents point to files instead of pasting them.

### Rules
- Refactoring existing code is allowed, inside a task.
- New dependencies: propose them in the task's plan; the author's go-ahead approves them. Prefer maintained no_std
  crates; write our own for hot-path code.
- Ask the author before anything needing sudo, large downloads, or a change to an accepted ADR. A changed design
  decision gets a new ADR (supersede, don't rewrite).
- Hot path: no allocation, no locks, no false sharing (pad to cache lines), batch where possible.
- Prefer primary sources: Intel SDM, AMD APM, UEFI, ACPI, virtio (OASIS), NVMe, RESP3 spec, OSDev wiki, crate docs.
- Keep reports to the author short; point to `file:line`.

## Environment and toolchain

- `rust-toolchain.toml` pins `nightly-2026-11-28` with `rust-src`, `llvm-tools-preview`, `rustfmt`, `clippy`, `miri`.
  Kernel target: `x86_64-unknown-none`. Edition 2024.
- Workspace: `kernel` (has `forced-target = "x86_64-unknown-none"`), `xtask` (host), `crates/*` (no_std logic crates,
  host-tested; today `timeconv`, `ring` (package `spsc-ring`: the bounded lock-free SPSC ring for cross-core
  messages) and `exec` (the per-core executor core: inline task slots, wakers, remote-wake inbox, sleep/doorbell
  handshake, timer heap) and `pci` (config-space logic: header, BAR sizing, capabilities, ECAM addressing, bridge
  walk) and `pool` (package `dma-pool`: DMA buffer pool logic, size classes, chunk carving, remote-free stack) and `virtio` (package `virtio-core`: virtio-pci init steps, split
  virtqueue, net header) and `resp` (zero-copy RESP2/RESP3 request parser and reply encoder) and `shard` (key hash, key→core routing, the
  command table with Redis's error texts) and `kv` (per-core string store over hashbrown, memory accounting,
  refcounted copy-on-write values lent across cores) and `netcfg` (the guest IPv4 configuration from fw_cfg:
  `<address>/<prefix> <gateway>` parsing and checks) and `steer` (frame classification, the symmetric TCP/IPv4 flow
  hash and its owner core for multiqueue steering, the forwarded-frame queue) and `nvme` (package `nvme-core`: NVMe
  registers, controller enable/disable/shutdown sequences, commands, completions, ring indices, Identify parsing) and
  `wal` (the write-ahead log: sector format with CRC32C and LSNs, group commit writer, torn-tail-aware recovery) and
  `memtable` (the per-core ordered skiplist of the LSM engine in a bump arena of chunks, tombstones and LSNs) and
  `heap` (the kernel heap: per-core size classes in 2 MiB chunks, lock-free remote frees, page-run large blocks) and
  `crc32c` (CRC32C, software and SSE4.2, shared by `wal` and `sstable`) and `sstable` (the LSM engine's table format:
  4 KiB-page data blocks with prefix-compressed keys, a block index, a cache-line-blocked bloom filter, a footer; a
  streaming builder and I/O-free decoders) and `lsm` (the LSM engine's logic without I/O: the manifest in two halves,
  the extent allocator of the table area, flush, point reads and recovery as step machines, a bounded-step sort; the
  range layout itself is `wal::superblock::layout`) and `flushgroup` (the device flush shared by every core: join,
  lead or wait, handoff of the next flush to a waiter, lock-free waker slots; ADR 0011);
  loom models under `--cfg loom`). The kernel is a library
  (`kernel/src/lib.rs`, crate `sifrdb_kernel`: all modules, `BOOTLOADER_CONFIG`, `init`, `testing`) plus a thin bin
  (`kernel/src/main.rs`). Kernel tests: `#[test_case]` unit tests inside the module they test (run by the lib's test
  binary); expected-panic and other own-entry-point tests in `kernel/tests/*.rs` with `harness = false`. Panic
  handlers print with `s_panic_println!`, which never waits on the serial lock. Root `cargo build/test` only
  touch host crates. **Never** build the kernel and host crates in one command (`--workspace`): Cargo merges their
  features (e.g. `bitflags/std`) and the kernel fails to build. Use `-p <package>` per package.
- Dev machine: Linux under WSL2, with `/dev/kvm` and `qemu-system-x86_64` (built with libslirp: every VM gets
  `-netdev user` for its virtio-net device; xtask checks once and fails clearly without it). Every VM also gets an
  NVMe device (behind a PCIe root port, on a 1 GiB sparse image under `target/`, 256 MiB per core, opened with
  `snapshot=on`). `--net tap` (`run`, `bench`) needs the
  host tap device `sifr0` (multi-queue, owned by the user, host 10.0.3.1/24, guest 10.0.3.2): the author creates it
  with `sudo scripts/tap-setup.sh` after every host/WSL restart; xtask fails with that hint when it is missing.
- rust-analyzer loads the root workspace and checks one package at a time (`.vscode/settings.json`).

## Commands

`cargo xtask` ([ADR 0008](docs/decisions/0008-build-tooling-xtask.md)); `build`, `run`, `test`, `qemu-test`, `check`,
`e2e`, `bench`, `fuzz` and `ci` exist. Options: `--release` (optimized build) and
`--features <list>` (kernel cargo features) for `build`/`run`/`qemu-test`; `--timeout <secs>` for `qemu-test`, `check`
and `ci` (per QEMU test run, default 120); `--full` for `ci` runs loom and miri for every crate (default: only crates
under `crates/` with uncommitted changes, or all when the toolchain, lockfile, workspace manifest or `ci` code
changed); `--no-x2apic` for `run`/`qemu-test` hides x2APIC (tests the xAPIC path); `--wal on|off` for
`run`/`qemu-test` is the key-value service's durability switch (fw_cfg `opt/sifrdb/wal`, default `on`: a write is
acknowledged once its write-ahead log record is on the NVMe disk; the lib test binary runs with it off and the WAL
tests open their own sessions; `bench` takes it too, default `off`); `--memtable <MiB>` for `run`/`qemu-test`/`e2e` is the size at which a core freezes
its memtable and flushes it to an SSTable (fw_cfg `opt/sifrdb/memtable`, 1-1024, default 16, at most a third of a
core's log; the LSM tests set their own small sizes; `e2e`'s restart check and crash loop default to 1 so every run
flushes, recovers tables and wraps logs in long runs); `--cache <MiB>` for `run`/`qemu-test`/`e2e` is the block cache
of SSTable blocks per core (fw_cfg `opt/sifrdb/cache`, 0-1024, 0 = none, default 64; point reads of tables look in it
first; `e2e` passes it to the restart check, the crash loop and the overwrite run);
`--hostfwd <port>` for `run` forwards host 127.0.0.1:<port> to the guest's echo server (10.0.2.15:7; try
`nc 127.0.0.1 <port>`); `--redis <port>` for `run` forwards it to the Redis server (10.0.2.15:6379; try
`redis-cli -p <port>`); `--net user|tap` for `run` and `bench` (default `user`, QEMU's slirp): `tap` puts the guest on
the host tap `sifr0` at 10.0.3.2 (address passed through fw_cfg `opt/sifrdb/net`; no forwards, try
`redis-cli -h 10.0.3.2`; vhost-net when `/dev/vhost-net` is usable; one VM at a time, a lock and a queue check refuse
a second; `bench --net tap --redis-baseline` puts the Redis guest on the same tap);
`--crash-iterations <n>` (only the crash loop, n iterations, ~7 s each on KVM) and `--seed <u64>` (its seed) for `e2e`;
`fuzz [target...]` (default all) takes `--time <secs>` per target (default 60), `--jobs <n>` (targets at once, default
all), `--list`, and `<target> --replay <file>` (rerun one artifact);
`--filter <substring>` for `qemu-test`/`check` runs only kernel tests whose name contains it (passed to the kernel
through QEMU `fw_cfg`, no rebuild; `harness = false` binaries boot only if their name contains it; 0 tests in total is
an error); `--shards <n>` for `qemu-test` (1-16, default 1) splits the lib's unit tests over n VMs at once (fw_cfg
`opt/sifrdb/test-shard` = `i/n`, test k runs in shard k % n, the filter applies within a shard; the shards must add up
to the total); `check` and `ci`'s unfiltered QEMU stages use 2. Every kernel build checks each function's stack frame against a 16 KiB budget (`xtask/src/frames.rs`,
via `llvm-objdump`); the boot CPU and every AP have 128 KiB stacks. QEMU uses KVM (`-cpu host,+invtsc`) when `/dev/kvm` works, else TCG (`-cpu max`); `SIFRDB_ACCEL=tcg` (or
`kvm`) forces one, e.g. `SIFRDB_ACCEL=tcg cargo xtask qemu-test --timeout 600` to check the TCG fallbacks (no
invariant TSC, no TSC-deadline, PM-timer calibration). `SIFRDB_JOBS=<n>` caps `ci`'s parallelism (default: all CPUs);
concurrent stages log to `target/xtask-logs/<stage>.log`. **`cargo xtask ci` is the gate**: a task is done only when it
exits 0. While iterating use `cargo xtask check` (seconds).

| Command | What |
|---|---|
| `cargo xtask build` | build the kernel and the UEFI image |
| `cargo xtask run` | boot headless in QEMU (serial on stdio) |
| `cargo xtask test` | host unit tests: `cargo test` for every workspace member except the kernel (from `cargo metadata`) |
| `cargo xtask check` | fast inner-loop gate: fmt check, clippy, host tests, debug QEMU tests (KVM; the lib in 2 shards) only |
| `cargo xtask qemu-test` | in-QEMU kernel tests (`#[test_case]`; exit via isa-debug-exit; `--features harness-selftest-fail` must fail; `--memtable` only affects tests that boot the service with the WAL on) |
| `cargo xtask e2e` | `--net tap` runs the multiqueue checks instead (needs `sifr0`; connections spread over the cores, a flow that changes queue after tun's flow expiry keeps working; ci's `e2e-tap` stage, skipped with its reason when `sifr0` is missing or busy). Default: end-to-end tests: boots the debug and release images with a hostfwd port to the guest's echo server (port 7), waits for its serial marker, checks echoes from the host (small, 1 MiB byte-exact, more clients than sockets, abandoned stream), runs the real `redis-cli` (from `redis-tools`) against port 6379 for every command, error reply, pipelining and large values, checks the guest's wall clock against the host's (boot line `time: wall clock`), and logs RTT/throughput; alongside, on the release image, restart keeps the data: writes on a private persistent NVMe image (fresh per run, deleted after; stale ones of dead runs swept), SIGKILL of QEMU, a reboot on the same image, every acknowledged write read back exactly (a 1 MiB memtable and a dataset of several, so every core recovers tables); and the crash loop (`xtask/src/e2e_crash.rs`, release image, own persistent image): 4 raw RESP clients write (SET incl. 64 KiB–1 MiB values, INCR/INCRBY, APPEND, DEL, multi-key DEL; pipelined and not) until a SIGKILL (random, or anchored on a flush or compaction line so it lands in one or its manifest commit; a 1 MiB memtable flushes and compacts every iteration (the writers go on until a compaction began), long runs must wrap a log and kill inside a flush and inside a compaction), some boots are killed during format/recovery, every reboot must come up and every key must read back as its last acknowledged state or a prefix of its unanswered commands; 3 iterations (~25-30 s), seed printed; and the overwrite run (`xtask/src/e2e_overwrite.rs`, release image, own persistent image of 64 MiB per core, the guest's flushes not passed to the host): 12 clients overwrite a key set of 40 % of every core's table area until each core flushed three times its area, no `-ERR disk full`, the levels below L0 within 1.5x the live data plus two memtables on every compaction line, a sample read back (~55 s); `--memtable <MiB>` sets the memtable size of the restart check and the crash loop, `--cache <MiB>` the block cache of all three; `--crash-iterations <n>` runs only the loop, `--seed <u64>` replays a plan; a failure keeps the serial logs in `target/e2e-crash/` |
| `cargo xtask bench` | boots the release image with the WAL off (`params.sifrdb_wal`, like Redis with persistence off), runs `redis-benchmark` over a fixed matrix (PING_MBULK/SET/GET, 1/8/12 clients, pipeline 1/16, 64 B values, 100k keys, `redis-benchmark --threads 4`, ~4 s per case; ~80 s on KVM) plus two GET cases over a larger key space (500k keys, 2M with the WAL on, where the reads go to the tables and the block cache), writes `target/bench/latest.json`, compares with `bench/baseline.json` (throughput -10%, p99 +20% flagged, an error only with `--strict`; a case redis-benchmark fails 3 times is always an error); `--repeat <n>` keeps medians, `--save-baseline` writes the baseline; `--redis-baseline` also runs the matrix against Redis (Debian 12 `redis-server`, default config, persistence off) in a Linux guest of the same VM shape as the `redis` section, and every run with a `redis` section at hand (this run's or the baseline's) prints SifrDB/Redis ratios (the first `--redis-baseline` downloads the Debian cloud image into `target/bench/` and installs Redis, ~2 min); `--wal on` is the durable path: SifrDB on a fresh persistent NVMe image whose flushes reach the host (fdatasync), fewer SET requests, `target/bench/latest-wal.json` against `bench/baseline-wal.json` (never compared across modes), and with `--redis-baseline` Redis runs AOF `appendfsync always` on a fresh NVMe data disk (checked through `INFO persistence`, recorded as the `redis` section's `persistence`; ratios refused between a durable and a non-durable side); not part of `ci` |
| `cargo xtask fuzz` | the cargo-fuzz targets of `fuzz/` (own workspace and `Cargo.lock`; needs `cargo install cargo-fuzz`): decoders of `resp`, `wal` (superblock, recovery over fuzzed regions with CRC fix-ups, a writer/torn-crash differential), `sstable` (footer, block, index, filter, whole table, a `Builder`-vs-`BTreeMap` differential), `netcfg`, `nvme-core` Identify, `steer`, the redo records and their replay (`kv_redo`); one `cargo fuzz build` (release, debug assertions, ASan into `target/fuzz/`), then every target for `--time` s, in parallel; seeds in `fuzz/corpus/<target>/` (read only; regenerate with `cargo test --manifest-path fuzz/Cargo.toml -- --ignored write_seeds`), growth in `target/fuzz-corpus/`, logs in `target/fuzz-logs/`; a crash prints the target and its artifact (`fuzz/artifacts/<target>/`) and exits 1 |
| `cargo xtask ci` | the gate: fmt check, clippy `-D warnings` (one run per package), host tests, `x86_64-unknown-none` build of the no_std crates, loom and miri (Stacked + Tree Borrows, many seeds) for the changed lock-free crates (all with `--full`; a skipped stage shows as `skip` with its reason), `fuzz` (every target 10 s, 6 at once, alongside loom/miri; `skip` without cargo-fuzz), QEMU tests (debug, `--release`, debug with `--no-x2apic`, each with the lib in 2 shards whose counts must add up, and a filtered run whose counts must add up to that total), harness self-test (must fail; the lib in 2 shards, one fails), e2e; every unfiltered run must report its test counts with 0 filtered out; independent stages run in parallel (loom/miri alongside, then a pool of QEMU runs; ~20 s warm); every stage runs, then a summary table with wall time; exit 1 if any failed |

## Code style

- `rustfmt.toml`: `max_width = 120`, `control_brace_style = "AlwaysSameLine"`, `use_small_heuristics = "Max"`.
- Each `unsafe` block has a `// SAFETY:` comment explaining the invariant.
- Logic that doesn't need hardware goes in a no_std crate under `crates/` so it can be tested on the host.

## Subagents (`.claude/agents/`)

| Agent | Role |
|---|---|
| `kernel-implementer` | implements one roadmap task, tests first |
| `test-engineer` | hardens the task's tests: criteria coverage, edge cases, races, mutation checks; test code only |
| `validator` | independent validation runs (repeats, TCG) for timing/SMP/concurrency tasks |
| `code-reviewer` | read-only review of the uncommitted diff |
| `spec-researcher` | finds the exact spec sections and register layouts |
| `perf-analyst` | runs benchmarks, compares to the baseline, reviews hot-path code |

## Decided (see ADRs)

0001 Redis KV first, SQL later · 0002 per-core WAL + LSM · 0003 NVMe + virtio-net, polled · 0004 smoltcp per core ·
0005 Seastar-style shared-nothing · 0006 host + QEMU + E2E + fuzz tests · 0007 beat Redis on the same VM shape ·
0008 cargo xtask, local only · 0009 device interrupts only while a core is idle · 0010 LSM data model (memory holds
only recent writes) and the layout of a core's range · 0011 one device flush shared by the cores' logs ·
0012 multi-key writes isolated against single-key commands, not crash-atomic · 0013 key expiry: absolute times stored
with the value, the rule for dropping expired entries, the clock.

## Still open

- Nothing recorded. (The on-disk layout of a core's range was decided in ADR 0010.)
