# 0006: Testing strategy

- Status: accepted
- Date: 2026-12-10

## Context

Every step has to be validated, and a kernel bug is expensive to find later.

## Decision

All four layers:

1. **Host unit tests**: logic lives in no_std + alloc crates under `crates/` and is tested on Linux with `cargo test`,
   proptest, loom (for concurrent structures) and miri.
2. **In-QEMU kernel tests**: `custom_test_frameworks`, results over serial, exit through `isa-debug-exit` with a
   pass/fail code, headless, with a timeout.
3. **End-to-end**: boot the full image with NVMe and virtio-net, drive it with redis-cli / redis-benchmark from the
   host, plus crash/restart durability tests.
4. **Fuzzing**: cargo-fuzz targets for the RESP parser and the WAL/SSTable decoders.

## Consequences

- `cargo xtask ci` runs layers 1–3 (fuzzing on demand with `cargo xtask fuzz`).
- Each roadmap task lists the tests it requires.
