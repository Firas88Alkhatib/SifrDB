# SifrDB: guide for Claude

SifrDB is a database unikernel written in Rust. The database **is** the OS: a single bootable image with no userspace,
no syscalls, and one address space, running directly in a VM (QEMU/KVM). It is influenced by the author's earlier OS
project HexSifr (https://github.com/Firas88Alkhatib/Hexsifr).

Phase 1 is a Redis-compatible key-value store; Phase 2 is relational SQL. Architecture:
[docs/architecture.md](docs/architecture.md).
Decisions: [docs/decisions/](docs/decisions/). Progress and next task: [docs/roadmap.md](docs/roadmap.md).

Status: the boot CPU comes up (UEFI, serial, ACPI/MADT, CPU map, LLFree frames, per-CPU slab heap, GDT/IDT/LAPIC, GS
per-CPU data, TSC clock and LAPIC timer), then starts every AP (INIT-SIPI-SIPI trampoline, guarded stacks) and runs the same
per-core init on each (core-ready barrier, `smp::run_on` cross-core calls, TSC warp check). M0 (workspace, xtask,
test harness, `cargo xtask ci`), M1 (1.1–1.3), 2.1 (`crates/ring`) and 2.2 (ring mesh, `kernel/src/mesh/`: `send`/`send_batch`/`poll` between cores) are
done; next: roadmap 2.3.

## How we work

Claude implements SifrDB (changed on 2026-12-10). Goals: **very optimized** code and **every needed test**.

### Task loop
1. Take the next unchecked task in [docs/roadmap.md](docs/roadmap.md). Restate its scope and acceptance criteria. Use
   `spec-researcher` first when the task touches hardware or a protocol. List any new crate and why.
2. `kernel-implementer`: tests first, then the code.
3. `test-engineer`: tests from the acceptance criteria and the spec, edge cases and races, and a mutation check that
   each important test can fail. Edits test code only; bugs it finds go back to step 2.
4. `validator`: run the full validation. On failure, back to step 2. After 3 failed attempts, stop and ask the author.
5. `code-reviewer`: blockers go back to step 2 (weak or missing tests go to step 3).
6. `perf-analyst` for tasks that touch the hot path (M4 on).
7. One commit for the task, directly on `main`, with the roadmap box ticked. Report to the author, then **wait for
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
  host-tested; today `timeconv` and `ring` (package `spsc-ring`: the bounded lock-free SPSC ring for cross-core
  messages; loom models under `--cfg loom`). The kernel is a library
  (`kernel/src/lib.rs`, crate `sifrdb_kernel`: all modules, `BOOTLOADER_CONFIG`, `init`, `testing`) plus a thin bin
  (`kernel/src/main.rs`). Kernel tests: `#[test_case]` unit tests inside the module they test (run by the lib's test
  binary); expected-panic and other own-entry-point tests in `kernel/tests/*.rs` with `harness = false`. Panic
  handlers print with `s_panic_println!`, which never waits on the serial lock. Root `cargo build/test` only
  touch host crates. **Never** build the kernel and host crates in one command (`--workspace`): Cargo merges their
  features (e.g. `bitflags/std`) and the kernel fails to build. Use `-p <package>` per package.
- Dev machine: Linux under WSL2, with `/dev/kvm` and `qemu-system-x86_64`.
- rust-analyzer loads the root workspace and checks one package at a time (`.vscode/settings.json`).

## Commands

`cargo xtask` ([ADR 0008](docs/decisions/0008-build-tooling-xtask.md)); `build`, `run`, `test`, `qemu-test` and `ci`
exist, `e2e`, `bench` and `fuzz` arrive with their milestones. Options: `--release` (optimized build) and
`--features <list>` (kernel cargo features) for `build`/`run`/`qemu-test`; `--timeout <secs>` for `qemu-test` and `ci`
(per QEMU test run, default 120); `--no-x2apic` for `run`/`qemu-test` hides x2APIC (tests the xAPIC path). QEMU uses KVM (`-cpu host,+invtsc`) when `/dev/kvm` works, else TCG (`-cpu max`);
`SIFRDB_ACCEL=tcg` (or `kvm`) forces one, e.g. `SIFRDB_ACCEL=tcg cargo xtask qemu-test --timeout 600` to check the
TCG fallbacks (no invariant TSC, no TSC-deadline, PM-timer calibration). **`cargo xtask ci` is the gate**: the
validator runs it, and a task is done only when it exits 0.

| Command | What |
|---|---|
| `cargo xtask build` | build the kernel and the UEFI image |
| `cargo xtask run` | boot headless in QEMU (serial on stdio) |
| `cargo xtask test` | host unit tests: `cargo test` for every workspace member except the kernel (from `cargo metadata`) |
| `cargo xtask qemu-test` | in-QEMU kernel tests (`#[test_case]`; exit via isa-debug-exit; `--features harness-selftest-fail` must fail) |
| `cargo xtask e2e` | end-to-end tests (redis-cli, crash/restart) |
| `cargo xtask bench` | benchmarks against `bench/baseline.json` |
| `cargo xtask fuzz` | cargo-fuzz targets |
| `cargo xtask ci` | the gate: fmt check, clippy `-D warnings` (one run per package), host tests, `x86_64-unknown-none` build of the no_std crates, loom and miri (Stacked + Tree Borrows, many seeds) for the lock-free crates, QEMU tests (debug, `--release`, and debug with `--no-x2apic`), harness self-test (must fail); every stage runs, then a summary table; exit 1 if any failed |

## Code style

- `rustfmt.toml`: `max_width = 120`, `control_brace_style = "AlwaysSameLine"`, `use_small_heuristics = "Max"`.
- Each `unsafe` block has a `// SAFETY:` comment explaining the invariant.
- Logic that doesn't need hardware goes in a no_std crate under `crates/` so it can be tested on the host.

## Subagents (`.claude/agents/`)

| Agent | Role |
|---|---|
| `kernel-implementer` | implements one roadmap task, tests first |
| `test-engineer` | hardens the task's tests: criteria coverage, edge cases, races, mutation checks; test code only |
| `validator` | runs the validation commands, reports pass/fail per stage |
| `code-reviewer` | read-only review of the uncommitted diff |
| `spec-researcher` | finds the exact spec sections and register layouts |
| `perf-analyst` | runs benchmarks, compares to the baseline, reviews hot-path code |

## Decided (see ADRs)

0001 Redis KV first, SQL later · 0002 per-core WAL + LSM · 0003 NVMe + virtio-net, polled · 0004 smoltcp per core ·
0005 Seastar-style shared-nothing · 0006 host + QEMU + E2E + fuzz tests · 0007 beat Redis on the same VM shape ·
0008 cargo xtask, local only.

## Still open

- Allocator details: whether to replace the pinned `buddy-slab-allocator` with per-core arenas (decide in 3.2 or 7.1).
- Exact on-disk layout (LBA ranges per core, SSTable block size), decided in M5–M7.
