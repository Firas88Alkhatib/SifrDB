# 0008: Build tooling: cargo xtask, local only

- Status: accepted
- Date: 2026-12-10

## Context

The current root crate uses `bindeps` plus `build.rs` to build the image and `cargo run` to start QEMU with a display.
We need headless test runs, E2E, benchmarks and one CI command, and host-testable library crates in the same workspace.

## Decision

A Cargo workspace (`kernel`, `xtask`, `crates/*`) with a host `xtask` binary providing
`cargo xtask build|run|test|qemu-test|e2e|bench|fuzz|ci`. xtask builds the kernel for `x86_64-unknown-none`, makes the
UEFI image with the `bootloader` crate, fetches OVMF, and runs QEMU headless. No hosted CI service; `cargo xtask ci`
is the single local gate.

## Consequences

- Replaces the root `build.rs` and the `bindeps` artifact dependency (roadmap 0.1).
- The pinned nightly is still needed for kernel features (`abi_x86_interrupt`, `custom_test_frameworks`).
- The kernel package uses nightly `per-package-target` (`forced-target = "x86_64-unknown-none"`), so it always builds
  for bare metal while `xtask` and `crates/*` build for the host. Consequence: never build the kernel and host crates
  in one Cargo command (`--workspace`), because Cargo unifies their dependency features (e.g. `bitflags/std`) and the
  kernel fails to build. Lint and build with `-p <package>`; `cargo xtask ci` does this.
