# SifrDB: guide for Claude

SifrDB is a database unikernel written in Rust. The database **is** the OS: a single bootable image with no userspace,
no syscalls, and one address space, running directly in a VM (QEMU/KVM). It is influenced by the author's earlier OS
project HexSifr (https://github.com/Firas88Alkhatib/Hexsifr).

Phase 1 is a Redis-compatible key-value store; Phase 2 is relational SQL. Architecture:
[docs/architecture.md](docs/architecture.md).
Decisions: [docs/decisions/](docs/decisions/). Progress and next task: [docs/roadmap.md](docs/roadmap.md).

Status: the boot CPU comes up (UEFI, serial, ACPI/MADT, CPU map, LLFree frames, per-CPU slab heap, GDT/IDT/LAPIC, GS
per-CPU data, TSC clock and LAPIC timer), then starts every AP (INIT-SIPI-SIPI trampoline, guarded stacks) and runs
the same per-core init on each (core-ready barrier, `smp::run_on` cross-core calls, TSC warp check). M0 (workspace,
xtask, test harness, `cargo xtask ci`), M1 (1.1–1.3), 2.1 (`crates/ring`) and 2.2 (ring mesh, `kernel/src/mesh/`:
`send`/`send_batch`/`poll` between cores) and 2.3 (per-core reactor, `kernel/src/reactor/`: run loop, `spawn`,
`request`/`notify`, `sleep`/`timeout`) are done (M2 complete), and 3.1 (PCIe: ECAM from MCFG, bridge walk, BARs mapped
uncached via `vmm::map_mmio`, `kernel/src/pci/`) and 3.2 (DMA memory, `kernel/src/memory/dma/`: `DmaRegion`, per-core
`DmaBuf` pools with lock-free remote free) are done (M3 complete), and 4.1 (polled virtio-net, one queue pair, split
ring, raw frames, `kernel/src/drivers/virtio_net/`) and 4.2 (smoltcp per core over it, TCP echo on port 7,
`kernel/src/net/`, reactor device-poll hook, `cargo xtask e2e`); next: roadmap 4.3.

## How we work

Claude implements SifrDB (changed on 2026-12-10). Goals: **very optimized** code and **every needed test**.

### Task loop
1. Take the next unchecked task in [docs/roadmap.md](docs/roadmap.md). Restate its scope and acceptance criteria. Use
   `spec-researcher` first when the task touches hardware or a protocol. List any new crate and why.
2. `kernel-implementer`: tests first, then the code; iterates with `cargo xtask check`, ends with `cargo xtask ci`.
3. In parallel: `test-engineer` (tests from the acceptance criteria and the spec, edge cases and races, a mutation
   check that each important test can fail; test code only) and `code-reviewer` (the implementation). Code bugs and
   review blockers go back to step 2 in one fix round; weak or missing tests to `test-engineer`. Small fixes get the
   orchestrator's own check instead of a second full review. A finding of a new, recurring kind is added to
   [docs/review-checklist.md](docs/review-checklist.md).
4. `cargo xtask ci` must exit 0 (the orchestrator runs it before the commit). `validator` only when the task touches
   timing, SMP or concurrency (repeated runs, TCG). After 3 failed fix attempts, stop and ask the author.
5. `perf-analyst` for tasks that touch the hot path (M4 on).
6. One commit for the task, directly on `main`, with the roadmap box ticked. Report to the author, then **wait for
   the go-ahead** before starting the next task.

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
  virtqueue, net header); loom models under `--cfg loom`). The kernel is a library
  (`kernel/src/lib.rs`, crate `sifrdb_kernel`: all modules, `BOOTLOADER_CONFIG`, `init`, `testing`) plus a thin bin
  (`kernel/src/main.rs`). Kernel tests: `#[test_case]` unit tests inside the module they test (run by the lib's test
  binary); expected-panic and other own-entry-point tests in `kernel/tests/*.rs` with `harness = false`. Panic
  handlers print with `s_panic_println!`, which never waits on the serial lock. Root `cargo build/test` only
  touch host crates. **Never** build the kernel and host crates in one command (`--workspace`): Cargo merges their
  features (e.g. `bitflags/std`) and the kernel fails to build. Use `-p <package>` per package.
- Dev machine: Linux under WSL2, with `/dev/kvm` and `qemu-system-x86_64` (built with libslirp: every VM gets
  `-netdev user` for its virtio-net device; xtask checks once and fails clearly without it). Every VM also gets an
  NVMe device (behind a PCIe root port, on a sparse image under `target/`).
- rust-analyzer loads the root workspace and checks one package at a time (`.vscode/settings.json`).

## Commands

`cargo xtask` ([ADR 0008](docs/decisions/0008-build-tooling-xtask.md)); `build`, `run`, `test`, `qemu-test`, `check`,
`e2e` and `ci` exist, `bench` and `fuzz` arrive with their milestones. Options: `--release` (optimized build) and
`--features <list>` (kernel cargo features) for `build`/`run`/`qemu-test`; `--timeout <secs>` for `qemu-test`, `check`
and `ci` (per QEMU test run, default 120); `--no-x2apic` for `run`/`qemu-test` hides x2APIC (tests the xAPIC path);
`--hostfwd <port>` for `run` forwards host 127.0.0.1:<port> to the guest's echo server (10.0.2.15:7; try
`nc 127.0.0.1 <port>`);
`--filter <substring>` for `qemu-test`/`check` runs only kernel tests whose name contains it (passed to the kernel
through QEMU `fw_cfg`, no rebuild; `harness = false` binaries boot only if their name contains it; 0 tests in total is
an error). Every kernel build checks each function's stack frame against a 16 KiB budget (`xtask/src/frames.rs`,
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
| `cargo xtask check` | fast inner-loop gate: fmt check, clippy, host tests, debug QEMU tests (KVM) only |
| `cargo xtask qemu-test` | in-QEMU kernel tests (`#[test_case]`; exit via isa-debug-exit; `--features harness-selftest-fail` must fail) |
| `cargo xtask e2e` | end-to-end tests: boots the debug and release images with a hostfwd port to the guest's echo server (port 7), waits for its serial marker, checks echoes from the host (small, 1 MiB byte-exact, more clients than sockets, abandoned stream) and logs RTT/throughput; later redis-cli and crash/restart |
| `cargo xtask bench` | benchmarks against `bench/baseline.json` |
| `cargo xtask fuzz` | cargo-fuzz targets |
| `cargo xtask ci` | the gate: fmt check, clippy `-D warnings` (one run per package), host tests, `x86_64-unknown-none` build of the no_std crates, loom and miri (Stacked + Tree Borrows, many seeds) for the lock-free crates, QEMU tests (debug, `--release`, debug with `--no-x2apic`, and a filtered run whose counts must add up), harness self-test (must fail), e2e; every unfiltered run must report its test counts with 0 filtered out; independent stages run in parallel (loom/miri alongside, then a pool of QEMU runs; ~20 s warm); every stage runs, then a summary table with wall time; exit 1 if any failed |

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
0008 cargo xtask, local only.

## Still open

- Allocator details: whether to replace the pinned `buddy-slab-allocator` with per-core arenas (deferred to 7.1;
  includes padding the PerCpuSlab locks).
- Exact on-disk layout (LBA ranges per core, SSTable block size), decided in M5–M7.
