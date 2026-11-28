# SifrDB: guide for Claude

SifrDB is a database unikernel written in Rust. The database **is** the OS: a single bootable image with no userspace,
no syscalls, and one address space, running directly in a VM (QEMU/KVM). It is influenced by the author's earlier OS
project HexSifr (https://github.com/Firas88Alkhatib/Hexsifr).

Design goals (from README): one address space, direct device I/O (NIC + disk, no filesystem), the database controls
memory (huge pages, layout), and one shared-nothing worker per core with no locks on the hot path.

Status: very early. Right now `src/main.rs` is still the `cargo new` hello-world, and there are no commits yet.

## How to work with me (the author)

- **No vibe coding.** The author implements SifrDB. Claude explains, reviews, and answers questions.
- Default help style: explain the concept or approach and show **short illustrative snippets in chat**. **Don't edit
  source files unless explicitly asked.**
- **Always ask; never assume.** If a design choice is open (see "Open decisions"), ask before writing anything that
  depends on it. Don't add dependencies, crates, or files on your own initiative.
- Prefer citing primary sources: Intel SDM, AMD APM, UEFI spec, virtio spec (OASIS), NVMe spec, OSDev wiki, crate docs.
- Keep answers concise. Point to `file:line` rather than pasting large blocks back.

## Environment and toolchain

- Toolchain: `rust-toolchain.toml` pins `nightly-2026-11-28` with `rust-src`, `llvm-tools-preview`, `rustfmt`,
  `clippy`. Target: `x86_64-unknown-none`. Nightly is required because of `bindeps`.
- `.cargo/config.toml`: `[unstable] bindeps = true` (artifact dependencies, used in HexSifr to build the kernel crate).
- Edition 2024. Dependency: `ovmf-prebuilt = 0.2.9` (UEFI firmware for QEMU).
- Dev machine: Linux under WSL2, with `/dev/kvm` available.
- rust-analyzer is configured for `x86_64-unknown-none` (`.vscode/settings.json`).

## Commands

- Run: `cargo run` (intended to build the image and boot it in QEMU; not wired up yet).
- Format: `cargo fmt`. Lint: `cargo clippy`.
- Tests: none yet (the testing approach is an open decision).

## Code style

- `rustfmt.toml`: `max_width = 120`, `control_brace_style = "AlwaysSameLine"`, `use_small_heuristics = "Max"`.
- Each `unsafe` block should have a `// SAFETY:` comment explaining the invariant.

## Open decisions (ask before assuming)

These are tracked in [docs/decisions/](docs/decisions/). When one is decided, record it as an ADR and update this list.

- Workspace/build layout: HexSifr-style (`kernel` crate as a bindeps artifact, `build.rs` using `bootloader` 0.11
  `UefiBoot` to produce `uefi.img`, QEMU + OVMF) or something else.
- Boot: UEFI vs BIOS, and which bootloader (or a custom one).
- Testing strategy: custom test framework in QEMU, host-side unit tests for `no_std` logic crates, or both.
- Drivers: virtio-net / virtio-blk vs NVMe, and polling vs interrupts.
- Network stack: own TCP/IP, `smoltcp`, or other. Wire protocol (custom, Redis RESP, PostgreSQL, ...).
- Storage engine: data model (KV, relational, ...), on-disk format (LSM, B+tree, log-structured), durability/WAL.
- Memory: allocator design, use of huge pages, per-core arenas.
- Concurrency: SMP bring-up, per-core sharding scheme, cross-core messaging.

## Docs map

- [docs/architecture.md](docs/architecture.md): the current architecture, kept in sync with decisions.
- [docs/decisions/](docs/decisions/): ADRs (`NNNN-title.md`, see `0000-template.md`).
