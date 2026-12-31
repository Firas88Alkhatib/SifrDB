# SifrDB task history

Full notes of finished roadmap tasks, moved out of [roadmap.md](roadmap.md) so that file stays short. Each task's
design decisions, measurements and **follow-ups** are here; follow-ups name the task that should pick them up, so
grep this file for a task's ID (e.g. `4.3`) before starting it.

## M0 Foundation (complete)

### 0.1 Workspace and xtask skeleton

- [x] **0.1 Workspace and xtask skeleton**
  - Root `Cargo.toml` becomes a workspace (`kernel`, `xtask`; `crates/*` added later). Remove root `build.rs`,
    `src/main.rs` and the `bindeps` artifact dependency.
  - `cargo xtask build` builds the kernel for `x86_64-unknown-none` and creates `target/.../uefi.img` with the
    `bootloader` crate. `cargo xtask run` boots it headless (`-nographic`, serial to stdio, KVM, q35, OVMF fetched by
    `ovmf-prebuilt`).
  - Accept: `cargo xtask run` shows "SifrDB Kernel starting..." on the terminal; xtask is clippy-clean (the kernel's
    existing clippy warnings moved to 0.4).
  - Done: the kernel uses `forced-target` (nightly `per-package-target`). Lint each package on its own
    (`cargo clippy -p xtask`, `cargo clippy -p SifrDB-kernel`): a `--workspace` build merges host features (e.g.
    `bitflags/std`) into the kernel and fails.
  - Tests: none beyond the boot smoke check (the harness arrives in 0.2).
### 0.2 In-QEMU test harness

- [x] **0.2 In-QEMU test harness**
  - Done: `kernel/src/testing.rs` runner + isa-debug-exit; `cargo xtask qemu-test` finds test binaries from cargo JSON,
    times out, and decodes exits in `qemu::Outcome`.
  - `#[test_case]` runner prints each test name and its result over serial; exits through `isa-debug-exit` (success/failure
    codes); panic in a test exits with failure; a QEMU timeout in xtask.
  - `cargo xtask qemu-test` builds the kernel test binary, wraps it in an image, runs it, and maps the exit code.
  - Accept: a passing and a deliberately failing sample test both produce the right exit status.
  - From the 0.1 review: find kernel binaries from cargo's JSON output (`executable` of `compiler-artifact`), since test
    binaries land in `deps/<name>-<hash>`; decode the isa-debug-exit code (`(value << 1) | 1`) in one place shared by
    `run` and `qemu-test`.
### 0.3 First kernel tests

- [x] **0.3 First kernel tests**
  - Done: the kernel is a lib (`sifrdb_kernel`: modules, `BOOTLOADER_CONFIG`, `init`, `testing`) plus a thin bin
    (`test = false`). Unit tests are `#[test_case]` in the module they test (lib test binary); expected-panic tests are
    `kernel/tests/*.rs` with `harness = false` (cargo reports them with `kind: ["test"]`, `profile.test: true`, so
    xtask needed no change). Panic handlers print through `s_panic_println!` (raw COM1 writes with bounded waits, no lock); fatal
    exception handlers `panic!` with CPU, error code, CR2 and stack frame instead of halting.
  - Harness work first (from the 0.2 review): make the panic path never deadlock on the serial lock (try-lock, then
    fall back to a raw COM1 writer); make the page-fault and double-fault handlers panic instead of `halt_loop()` so
    tests report instead of timing out; add expected-panic support (a separate `harness = false` test binary needs a
    `lib.rs` split; check cargo still reports `profile.test: true` for it).
  - Heap Box/Vec allocation, frame allocation (4 KiB and 2 MiB alignment, free and reuse), CPU map contents, GS
    `get_cpu_id`, breakpoint exception returns, page-fault handler reached (expected-panic test).
### 0.4 `cargo xtask ci` and cleanup

- [x] **0.4 `cargo xtask ci` and cleanup**
  - Done: `cargo xtask test` (host members from `cargo metadata`, kernel excluded) and `cargo xtask ci` (stages fmt,
    clippy per package, host-tests, qemu-tests, qemu-tests-release, harness-selftest; continues past failures, prints
    a summary table). Kernel clippy-clean with `-D warnings`; the GDT is ring 0 only (no user segments, TSS at 0x18,
    checked against GDTR and the busy TSS descriptor). Unused vectors 33/35 and the commented-out scheduler stubs
    were removed. `get_cpu_info()` returns `&PerCPU` (was an aliasable `&mut`); EOI writes the LAPIC register directly.
  - `ci` = fmt check, clippy (`-D warnings`, one invocation per package), host tests, QEMU tests.
    `ci` also runs `qemu-test --features harness-selftest-fail` and requires it to fail, so a harness that always
    reports success is caught.
  - Make the kernel clippy-clean (10 existing warnings: unused vectors, `GDT` acronym, needless casts, ...), and fix
    the other small issues found in M0 (each listed in the commit). (`kernal_start` was renamed in 0.3.)
### Tooling: faster validation loop

- [x] **Tooling: faster validation loop** (2026-12-12, not a numbered task)
  - `ci` runs loom and miri (its three runs at once, each with its own target dir) in the background from the start,
    fmt/clippy/host-tests/no-std-build in order on the terminal, then a `kernel-builds` stage (debug, release,
    self-test variants) and one pool of QEMU runs for the four QEMU stages (`SIFRDB_JOBS` CPUs, default all; 4 per VM).
    Concurrent stages log to `target/xtask-logs/<stage>.log` and print one block each; the summary keeps a fixed order
    and shows wall time. Warm: about 113 s before, about 21 s after.
  - `cargo xtask check`: fmt, clippy, host tests, debug QEMU tests (about 6 s warm). `qemu-test` boots its VMs in
    parallel and reuses up-to-date UEFI images.
  - `qemu-test`/`check --filter <s>`: xtask passes `-fw_cfg name=opt/sifrdb/test-filter,string=<s>`; the runner
    (`kernel/src/testing.rs`, reader in `kernel/src/drivers/fw_cfg.rs`) runs only tests whose full name contains `<s>`
    and prints `test result: ok. N passed; M filtered out`. A `kernel/tests/*.rs` binary boots only if its name contains
    `<s>`. A filter that matches no test anywhere fails.
  - xtask no longer passes `cargo run`'s `CARGO_PKG_*`/`CARGO_MANIFEST_*` variables to its cargo children (they made
    `ring`'s build script rerun, so every `cargo xtask` after a `ci` recompiled xtask's dependencies).

## M1 Time and SMP

### 1.1 Clock

- [x] **1.1 Clock**: TSC frequency from CPUID 0x15/0x16, or calibrated against the ACPI PM timer/HPET; monotonic
  `now()`; LAPIC timer calibration. Tests: monotonicity, a 10 ms busy-wait measured within tolerance.
  Follow-ups from 0.4: decide x2APIC vs xAPIC once per core so EOI is a single WRMSR on the hot path; keep per-core
  timer state in an `UnsafeCell` behind an `unsafe fn` (interrupts disabled, current core only) to reach the x2apic
  crate's `&mut self` operations; strengthen the EOI test with a self-IPI once IPIs exist.
  - Done: `kernel/src/time/` (`tsc::read` = `lfence; rdtsc`, `pm_timer`, `now()`, `busy_wait`, `Instant`) and the host
    crate `crates/timeconv` (division-free `Scale` mul/shift, `Instant`, PM-timer wrap, median). TSC Hz source order:
    hypervisor leaf 0x40000010 (trusted only for the `KVMKVMKVM`, `VMwareVMware` and `TCGTCGTCGTCG` signatures, as in
    Linux), CPUID 0x15, PM-timer calibration (median of 5 × 50 ms; rejected on HW_REDUCED_ACPI); `init` fails if none
    works. CPUID 0x16 is only logged (it is the nominal base frequency, not the TSC frequency).
    KVM runs with `-cpu host,+invtsc` (QEMU then also provides 0x40000010: TSC 1996206 kHz, LAPIC 1 GHz); TCG falls
    back to the PM timer. LAPIC timer Hz is measured once on the BSP (median of 3 × 10 ms, divide 16) and stored
    globally; the leaf value is used only if it agrees within 2%. `PerCPU` stores the APIC mode (`LapicRegs`, read from
    IA32_APIC_BASE) and EOI reads it with one GS-relative load; `LapicState` (crate `LocalApic`, LVT cache) is behind
    `unsafe per_cpu::with_local_apic(closure)` (interrupts off; a debug-build flag catches re-entry). One-shot arming
    uses TSC-deadline when supported, else a count; the timer vector's handler counts with one GS-relative `add`.
    `LapicState::write_icr(dest, low)` writes the ICR correctly in both modes (ready for 1.2). `SIFRDB_ACCEL=kvm|tcg`
    forces the accelerator.
  - Follow-ups: HPET as another calibration source (hardware-reduced ACPI has no PM timer); per-core TSC offset check
    once APs run (1.3; all vCPUs share one TSC under KVM); a callback/reactor hook for timer interrupts (2.3: done, the
    reactor arms the one-shot and the handler only counts); the `x2apic` crate's `send_ipi_self` writes to MMIO offset
    0xFFFF in xAPIC mode and `send_ipi` puts the xAPIC destination in the wrong ICR bits, so IPIs (1.2) must use
    `LapicState::write_icr`, not the crate.
### 1.2 AP trampoline

- [x] **1.2 AP trampoline**: INIT-SIPI-SIPI, real mode → long mode trampoline below 1 MiB, a stack per AP (guard page).
  Also give the IST stacks (double fault etc., `cpu/gdt.rs`) guard pages: today they come from the heap, so an overflow
  during panic formatting silently corrupts the heap (0.3 review).
  Tests: every AP reaches Rust code and reports its APIC ID.
  - Done: `kernel/src/cpu/smp/` starts the APs one at a time from `lib::init` (after `init_lapic_timer`) with
    `LapicState::write_icr` (INIT, 10 ms, SIPI, 200 µs, a second SIPI only if the trampoline has not set `started`,
    then 100 ms for `ready` or an `Err`). The trampoline (`smp/trampoline.rs`, AT&T `global_asm!`) is copied into a
    page below 0xA0000 taken by `BootFrameAllocator::alloc_below` before LLFree exists; a parameter block at offset
    0x800 carries the GDT, far pointers, the BSP's CR0/CR4/EFER/PAT, CR3s, stack, entry and CPU index. The AP switches
    modes on transition page tables (4 frames, the highest free ones below 4 GiB via `alloc_top_below`: a copy of the
    active tables along the path to the trampoline page, sharing every other mapping, plus its identity map), reloads
    GDTR with the GDT's physical-memory-window address and calls `ap_entry`, which loads the kernel CR3, points GS at
    its CPU-map entry, records its APIC ID and RSP, sets `ready` (release) and halts. `memory/vmm.rs` claims a free
    higher-half level-4 entry and maps guarded stacks (4 KiB guard unmapped, RW + NX pages from LLFree, bump
    allocated): 128 KiB per AP and the 16 KiB IST stacks (the heap version is gone). Verified under KVM (x2APIC and
    xAPIC) and TCG.
  - Follow-ups: start the APs in parallel (one INIT-SIPI-SIPI broadcast or overlapping waits) to cut the ~10 ms per AP
    boot cost; the APs' missing GDT and IDT (an NMI would triple-fault) were resolved in 1.3; a huge page on the
    trampoline's path in the active tables could be split instead of refused; `LapicState::write_icr` panics (and leaves
    the debug `lapic_borrowed` flag set) if an xAPIC never accepts an IPI; the 5 reserved low pages are never reclaimed.
    `cargo xtask ci` runs the debug QEMU tests a second time with x2APIC hidden (`--no-x2apic`), so the xAPIC IPI path
    is covered.
### 1.3 Per-core init on APs

- [x] **1.3 Per-core init on APs**: GDT/TSS/IDT/LAPIC/GS on every AP, a "core ready" barrier. Tests: every core's
  `get_cpu_id` is unique and matches the CPU map; heap and frame allocation work concurrently on all cores.
  - Done: `ap_entry` records its APIC ID, releases the trampoline block (so the BSP starts the next AP meanwhile), then
    runs `set_cpu_id` + the same `per_cpu_init` as the BSP (LAPIC in this core's mode, GDT/TSS with guarded IST stacks,
    GS → its own `PerCPU`, interrupts on; the LAPIC timer frequency stays the BSP's calibration). The IDT is loaded
    first, every gate names `gdt::KERNEL_CODE_SELECTOR` (0x08) explicitly, and the trampoline GDT is now [null, 64-bit
    code 0x08, data 0x10, 32-bit code 0x18], so an exception on an AP before its own GDT is loaded is delivered and
    reported (checked once with a temporary `int3` there); the IST vectors (NMI, #DF, #MC) stay fatal until `gdt.load()`
    (no TSS yet). Each AP reports in a cache-line `ApStatus` (`Offline`/`Started`/`Ready`/`Failed` + a `&'static str`);
    `smp::init` waits for all (1 s), else `Err` naming the CPU and APIC ID. Ready APs idle in `call::serve` (`cli`,
    scan, `sti; hlt`). Cross-core calls `run_on(cpu, fn(usize) -> u64, arg)` and `run_on_all`: one two-cache-line slot
    per (target, caller) pair (request line written by the caller, response line by the target; no CAS, no lock),
    release/acquire sequence numbers, one fixed IPI on `CALL_VECTOR` (0x30; the handler counts in `PerCPU.call_ipis` and
    EOIs), 5 s timeout (then that slot is poisoned). A waiting serving AP keeps running calls to itself, so A ↔ B and A
    → B → A complete; a nested call to a target the same core is already waiting on is `Busy`. An AP marks itself online
    for calls before it reports `Ready`. The BSP never serves: `run_on(0)` from an AP is `Offline`, `run_on_all` from an
    AP skips it. `LapicState::send_ipi` added. TSC warp check (`smp/tsc_sync.rs`, like Linux `check_tsc_warp` but
    lock-free with `fetch_max`): all cores for 5 ms; measured 0 ticks under KVM (x2APIC and xAPIC) and TCG; tolerance 1
    µs, above it `init` warns and `time::now()` is per-core monotonic only; a 50 ms artificial skew on CPU 1 is detected
    (test). Boot: "3 APs ready in ~32 ms" (KVM). **SMP-unsafe heap fixed**: `buddy-slab-allocator`'s `ax-kspin`
    `SpinRaw` locks are no-ops without the `smp` feature; the kernel now enables `ax-kspin/smp` (direct dependency only
    for the feature, same version), and a compile-time assert (`size_of::<SpinRaw<()>>() > 0`) fails the build without
    it. Verified: with the feature removed (and the assert disabled), `heap_works_concurrently_on_every_core` failed 3
    of 3 runs under KVM.
  - Follow-ups: the BSP does not serve calls; a parked failed AP still runs on the trampoline's GDT if it failed before
    `per_cpu_init` loaded its own; the heap's `SpinRaw` locks don't disable interrupts, and the serial and `vmm`
    `spin::Mutex`es don't either (serial printing does), so an interrupt handler that allocates, maps or logs through
    them on a core holding them would deadlock (no handler does today; `with_local_apic` runs with interrupts off, so it
    is not affected); `x2apic`'s `enable` unmasks LINT0/1 with vector 0 on every core (pre-existing); the real
    cross-core rings replace `run_on` on hot paths (2.1–2.2); re-run the warp check on hardware without a shared TSC
    (and decide whether `now()` needs per-core offsets); 7.1: the `PerCpuSlab`s are packed next to each other in one
    boot allocation, so their locks share cache lines (false sharing): pad them or move to per-core arenas. 2.1: the
    `run_on` request line also holds the caller-only `busy`/`poisoned` flags, which the target's scans read along with
    `seq`; split them off (or drop `run_on` for the rings).

## M2 Per-core runtime

### 2.1 `crates/ring`

- [x] **2.1 `crates/ring`**: bounded lock-free SPSC with cache-line padding and batch push/pop. Tests: host unit,
  proptest, loom, miri.
  - Done: `Ring<T, N>` (no_std, no alloc): `N` slots inline as `UnsafeCell<MaybeUninit<T>>`, `N` a power of two
    (compile-time assert, so the mask is a constant), all `N` slots usable. Free-running `usize` `tail`/`head` (wrap at
    `usize::MAX`), each alone on a 128-byte-aligned block (x86's spatial prefetcher pulls 128-byte line pairs, so 64
    would still couple them); the split flag sits in the producer's block, so the slots start at offset 256 and a
    64-byte message fills exactly one line. `split(&self)` (an atomic flag, once) returns the only `Producer` and
    `Consumer`: `Send` (if `T` is), not `Clone`, not `Sync` (compile-fail doctests). Each handle keeps its own index and
    a cached copy of the other side's (Rigtorp-style, but in the handle, so in the owning core's memory, not in the
    ring). An operation for `k` items loads the other side's index (Acquire) only if the cache shows fewer than
    `min(k, N)` (so `consume(usize::MAX, ..)` does not reload when the cache covers the ring), at most once per call;
    publishing is one Release store per call. Batch counts are clamped to `N`, so the slot-range bounds checks fold
    away. API: `try_push`/`try_pop`, `push_slice` (`T: Copy`, `copy_nonoverlapping` in up to two runs), `push_iter`
    (takes an item only when it has a slot), `pop_batch(&mut [MaybeUninit<T>])`, `pop_slice` (`T: Copy`),
    `consume(max, FnMut(T))`. `consume` and `push_iter` publish through a drop guard, so a panicking callback/iterator
    causes no double drop or loss. `len`/`is_empty`/`is_full`/`capacity` on the ring and on both handles. `const fn
    new()` (statics) and `init_in_place(&mut MaybeUninit<Self>)` (writes only the indices: no stack copy of the slots).
    `Drop` drops `head..tail`. Loom: `cfg(loom)` swaps atomics and `UnsafeCell` in `src/sync.rs` (`with`/`with_mut`
    API on both). Tests: 26 unit tests and 4 proptests (op sequences vs a bounded `VecDeque` at N = 1, 2, 8 and with
    owned items counting drops; random start index incl. near the wrap), 8 doctests (7 compile-fail), 3 + 9 loom
    models (exhaustive; external API in `tests/loom.rs`, wrap starts, `pop_batch`, split races, `len` bounds in
    `src/loom_tests.rs`; ~11 s), 3 two-thread stress tests (2 M items debug, 20 M release, 2 000 under miri), all but
    proptest under miri with Stacked and Tree Borrows, and the stress tests with 4 scheduler seeds. Mutation check
    (test-engineer): weakening every Acquire/Release, a second `split`, `len` load order and clamp, off-by-ones, wrap
    arithmetic, refresh logic and the drop guards are each caught. New `ci` stages: `no-std-build` (`cargo build
    --target x86_64-unknown-none` for `ci::NO_STD_CRATES`: `spsc-ring`, `timeconv`), `loom` (`--cfg loom` appended to
    `RUSTFLAGS`, `cargo test --release --tests`, own `target/loom`) and `miri` (three runs, flags appended to
    `MIRIFLAGS`) for `ci::CONCURRENT_CRATES` (`spsc-ring`). Loom is a `[target.'cfg(loom)'.dependencies]` entry (the
    library's `sync` module needs it; a dev-dependency is invisible to the library), proptest a dev-dependency (`std`
    feature only). The package is `spsc-ring` (directory `crates/ring`): the crypto `ring` is in `Cargo.lock` (through
    xtask's dependencies) and `cargo test -p xtask -p ring` fails as ambiguous.
  - Follow-ups: 2.2 decides where the N×N rings live (one heap block per receiving core keeps a core's inbound rings
    together) and the message type; no codegen/throughput benchmark yet (perf-analyst from M4). Carried from 1.3: the
    `run_on` request line also holds the caller-only `busy`/`poisoned` flags, which the target's scans read along with
    `seq`; split them off, or drop `run_on` from the hot paths once the rings carry the messages (2.2).
### 2.2 Ring mesh

- [x] **2.2 Ring mesh**: a ring for every ordered pair of cores (N×N), set up in the kernel. Tests: cross-core
  ping-pong, all-to-all message count.
  - Note from 2.1: each core keeps its `Producer`/`Consumer` handles in its own memory (they write their index and
    cached index on every operation), never in an array shared between cores.
  - Done: `kernel/src/mesh/` (`spsc-ring` is now a kernel path dependency). `Message` is `repr(C, align(64))`, 64 bytes
    (`kind: u32`, `flags: u32`, `tag: u64`, `payload: [u64; 6]`; the source is implied by the ring), `Copy`;
    `RING_CAPACITY` 256, so a ring is 16 640 B and the mesh `N·(N−1)·(256 + 64·256)` B (195 KiB at 4 cores, 64 MiB at
    64). `mesh::init` runs after `smp::init` in two `run_on_all` steps: (1) each core allocates its own handle set (one
    128-byte-aligned heap allocation: header, `N−1` producers, `N−1` consumers, `N−1` staged producers) and its
    inbound block (one LLFree `allocate_order` block on that core, so from its reservation; power-of-two: 64 KiB at
    4 cores, 1 MiB at 64, 4 MiB for 128–253 cores, 8 MiB up to 256 (`MAX_CPUS`)), builds the rings with
    `init_in_place`, splits them, keeps the consumers and stages the producers; (2) each core moves the producer for
    each destination from that destination's staging area into its own set (every set is written only by its owner)
    and stores the set's address in `PerCPU.mesh`. The hot path reads a never-rewritten `READY` flag (own 128-byte
    line) and `PerCPU.mesh` with one GS-relative `mov`. `send(dst, msg) -> Result<(), SendError>` (`Full`,
    `NoSuchCore` for self or ≥ N, `NotReady` before `init`; each hands the message back, `into_inner`);
    `send_batch(dst, &[Message]) -> Result<usize, BatchError>` (`Ok(0)` for a full ring, `NoSuchCore`/`NotReady`);
    never a panic. `poll(max, f)` starts at the ring after the last one it took messages from and takes one `consume`
    batch per ring (one `head` publish), so every non-empty ring is served within `N−1` calls. Producers and consumers
    are borrowed separately, so a `poll` callback may `send` (replies). `poll` marks its consumers busy in every
    build: a nested `poll` panics in debug builds and returns 0 in release builds; and while a core is inside `poll`,
    its `run_on` waits do not serve incoming calls (`mesh::polling_here`, checked in `call::Calls::wait`), so a call
    can never nest a `poll` (a call chain back to the polling core waits until `poll` returns, i.e. times out). A
    debug flag (`sending`) catches a `send` from a handler that interrupted a `send`. Tests: 22 `#[test_case]` in
    `mesh/tests.rs` (layout and block order; topology: one distinct ring per ordered pair, consecutive in the
    receiver's block, block LLFree-allocated and outside the heap, GS reaches each core's own set, sets share no
    128-byte block with each other or a ring, each producer feeds exactly its pair's ring; error variants on the BSP
    and every AP; ping-pong BSP↔AP and AP↔AP; all-to-all with per-pair sequence numbers; backpressure and
    `send_batch` partial counts; round-robin order, one batch per ring and fairness on every core; replies and
    forwards from `poll` callbacks, also through full rings; a 130-core-sized order-10 block; a call to a polling core
    deferred until `poll` returns; two measurements) and `kernel/tests/mesh_reentry.rs` (before `init` every call is
    refused with `NotReady`; a nested `poll` panics in debug builds and returns 0 in release builds).
    Measured, CPU 1 ↔ CPU 2 (receiver checks every message): KVM release ping-pong median 90 ns, p99 130 ns, ~208 M
    msgs/s one-way in batches of 32; KVM debug ~270 ns median, ~76 M msgs/s; TCG ~3.5 µs, ~4 M msgs/s (vCPUs are not
    pinned under WSL2, so these vary).
  - Follow-ups: the APs' idle loop (`call::serve`) does not poll the mesh and nothing wakes a sleeping receiver: the
    reactor (2.3) polls and decides on a wakeup IPI (done in 2.3); the power-of-two inbound block wastes up to half (16
    KiB of 64 KiB at 4 cores, ~2 MiB of 4 MiB from 128 cores): free the tail frames or split into 2 MiB chunks; handle
    sets come from the shared heap (core-local only by slab, not NUMA): move to per-core arenas (7.1); an idle
    `poll` loads every inbound `tail` (`N−1` lines, shared while idle; a summary bitmap could cut that at high core
    counts); a `run_on` chain from a `poll` callback back to the polling core now times out (and poisons that slot)
    instead of running: the reactor (2.3) should make cross-core requests asynchronous over the mesh rather than
    `run_on` (done in 2.3: `reactor::request`); still open from 1.3/2.1: the `run_on` request line holds the caller-only
    `busy`/`poisoned` flags next to `seq` (`run_on` is now off the message path, so this only costs control calls).
### 2.3 Reactor

- [x] **2.3 Reactor**: a polling run loop per core and a minimal async executor (no hot-path allocation). Tests: task
  wake/poll order, cross-core request/response future.
  - Done: new no_std crate `crates/exec` (in the ci no-std build, loom and miri lists): `Executor<R, TASKS, SLOT>`
    (pinned; futures stored inline in fixed slots, `spawn` refuses with `Full`/`TooBig` and hands the future back;
    intrusive FIFO ready queue; a task woken during its own poll runs once more after the others; free list LIFO;
    `shutdown` drops pending tasks through `&self`, so their `Drop` may wake or spawn), wakers are one `u64` word (core
    8 bits, slot 16, generation 40; no allocation, `Send + Sync`, a stale generation is a no-op, a slot at the last
    generation is retired), local wakes touch no atomics, remote wakes go through a lock-free two-level bitmap `Inbox`
    with a per-slot `fetch_max` generation; `SleepFlag` is the Dekker sleep/doorbell protocol (owner: swap, full fence,
    re-check; waker: publish, full fence, load, swap: at most one doorbell per announced sleep, none while the owner
    runs; `publish_fence` + `needs_doorbell_fenced` batch it); `TimerHeap` is an indexed binary min-heap on `(deadline,
    seq)` (FIFO ties, O(log n) cancel, `next_deadline`). Kernel `kernel/src/reactor/`: one `Reactor` per core (one heap
    allocation by that core, reached through `PerCPU.reactor`, ≈ 171 KiB at 256 tasks × 512 B, 256 timers, 128 requests
    in flight); each pass serves `run_on` calls, one mesh batch (64), due timers and at most 64 tasks, then rings the
    doorbells it owes: sends and remote wakes inside a pass only mark the destination, and the pass ends with one fence
    and one load of each marked core's sleep flag (`WAKE_VECTOR` 0x31 IPI only to a core that announced a sleep);
    outside a pass (`run_on` bodies and waits, the BSP outside `block_on`, raw mesh users) each send checks at once.
    Idle passes poll for 100 µs, then the core sleeps (flush, `cli`, announce, re-check, LAPIC one-shot for the next
    timer, `sti; hlt`); the one-shot is re-armed unless the deadline, the timer-interrupt count and
    `LapicState::timer_epoch` (bumped by every arm/disarm/calibration) are unchanged. A source's ring is read only while
    no reply to it is deferred, at most as many messages as the ring back has room for (at least one) within the
    deferred queue's room (`mesh::poll_limited`; the sleep re-check uses the same limit, `mesh::has_pending`), so a peer
    that stops reading stalls only its own traffic and the core sleeps with a 50 µs retry timer. APs enter the loop from
    `call::serve` after `reactor::init`; the BSP drives its executor in `block_on`. Requests: `request(dst, msg)` is a
    future (pending table keyed by a generation-tagged `tag`, only a reply from `dst` completes it; reply or
    `NoHandler`/`NoSuchCore`/`Busy`; every request gets exactly one answer, `FLAG_NO_REPLY` if the handler has no reply;
    a dropped request keeps its entry, abandoned, until its answer is read, and a late reply is counted and dropped);
    handlers are a static `kind → fn` table and run inside the mesh poll (unknown one-way kinds are counted);
    `notify(dst, msg)` sends one-way. Reply room (pair-deadlock fix): requests and `notify` send only while the ring has
    more than half its slots free (else `Full`), and answers are bounded by the requester's `PENDING` = half a ring of
    entries, so an answer always fits and two cores can't each wait for the other to read (raw `mesh::send` users are
    outside this; the deferred queue and read limit cover them). `sleep`, `sleep_until`,
    `timeout`; `spawn`, `spawn_on` (through `run_on`). `memory::heap_allocator` counts allocations per core under
    `cfg(test)`. `spsc-ring` gained `Producer::free` and `Consumer::available` (cache-first, like the batch operations).
    Tests: `crates/exec` 23 unit tests + 2 proptests (executor and timer heap against models), a 4-thread lost-wakeup
    stress test, 6 loom models (remote wake vs sleep, ≤ 1 doorbell per announce with two wakers, no doorbell while
    running, stale vs current generation, waker clone/wake/drop across threads, Release-store publishes with one batched
    fence; preemption bound 2; ci's loom stage 20 s; removing either fence fails them), miri (Stacked + Tree Borrows;
    stage 23 s), 12 doctests (the `compile_fail` limits and `!Send`/`!Sync`/`!Unpin`); kernel `reactor/tests.rs` 32
    `#[test_case]` (order, wakes and stale wakers on every core; `spawn_on`; table limits without allocation; requests,
    errors, timeouts, late and forged replies, replies from the wrong core, a full pending table; all-to-all storms; no
    allocation on the request path; doorbells, lost-wakeup sweeps across the sleep transition (single sends, batches,
    remote wakes), one doorbell per batch, none to a busy core; a stalled peer stalls only its own traffic and the core
    still halts; two cores flooding each other with `notify` still answer each other's requests (fails without the
    reply room); a `run_on` wait and the end of a busy pass ring the doorbells the pass owes; timers: never early,
    order, dropped timers, re-arming after an earlier deadline or after another LAPIC arming; measurements; the
    lost-wakeup sweeps run 6000 hand-offs in release, 1500 in debug) and 3 expected-panic binaries (`block_on` nested,
    from a task, from inside a mesh poll callback). The kernel test runner prints each test's wall time (`[ok] (x
    ms)`).
    Measured (KVM, 4 vCPUs, unpinned under WSL2, so noisy; release): request/response CPU 1 → CPU 2 median 160–170 ns,
    p99 ~300 ns; 32 tasks pipelining 28.8–30.5 M req/s with per-pass doorbells (26.8–27.0 M with a check per send); raw
    mesh ping-pong median 90 ns (unchanged from 2.2), one-way ~220 M msgs/s; debug request median ~480 ns, ~5 M req/s;
    waking a halted AP by a message ~50–55 µs (WSL2 nested-virt IPI-to-halted-vCPU cost); sleep lateness worst ~130–240
    µs (same cause).
  - Follow-ups: the BSP joins the reactor for good (today only inside `block_on`); handlers are synchronous fns
    (async handlers, or spawning per request, when the KV needs I/O); a deferred reply (and a ring skipped for it)
    retries every 50 µs from the loop instead of on ring space; a `Request` that finds its ring full yields and
    retries (busy, no backoff); `Sleep` cancels its timer on drop but leaves a stale LAPIC arming to fire (one
    spurious wake); tests that use the raw mesh detach the reactors (`reactor::detach_mesh`); a remote wake touches
    three inbox lines plus a `fetch_max` loop (fine for now); `TimerId` generations are `u32` and wrap (a stale
    cancel after 2^32 reuses of one slot hits the new timer; untested); the `cli` before `announce` is not testable
    by mutation (it matters only for an IPI in the ~100 ns between the re-check and `hlt`); the inbox's summary
    ordering is only loom-checkable (x86's locked RMWs hide a weaker ordering); the three-thread loom models do not
    finish unbounded (bound 2); `read_limit` caps one-way messages by the room back too (a source flooding one-way
    messages while the ring back is full is read one message per pass).

## M3 PCI and memory for DMA

### 3.1 PCIe

- [x] **3.1 PCIe**: ECAM from ACPI MCFG, device enumeration, BAR sizing and uncached mapping. Tests: the NVMe and
  virtio-net devices are found under QEMU.
  Follow-up from 0.4: map device MMIO (BARs, LAPIC) uncached explicitly instead of relying on the firmware MTRRs.
  - Done: `crates/pci` (package `pci`, kernel dependency `pci_crate`; no_std, no `unsafe`): `ConfigSpace` /
    `ConfigAccess` traits, `EcamRegion` (MCFG's base is the ECAM address of bus 0 even when the start bus is not 0, as
    in Linux `pci_mmconfig_alloc`/`pci_dev_base` and FreeBSD `pcie_cfgregopen`: address `base + (bus << 20 | dev << 15
    | fn << 12)`, window `[base + (start << 20), base + ((end + 1) << 20))`), `ecam_regions` (MCFG entries → regions;
    bad bus range, misaligned or > 2^52 base, overlap and too many entries are errors), `Header`, BAR decode and
    sizing (Linux `probe.c`: decode off, all ones, restore, size = lowest writable bit; 64-bit BARs, I/O BARs with
    hardwired upper bits, reserved types; host bridges keep decode on, as Linux's `mmio_always_on`), the capability
    walk (stops at pointers below 0x40 and at revisited offsets, so ≤ 48 entries), `MsixCap`, `VirtioCap` (length and
    BAR checked), `probe`, `walk` (bridges, breadth-first, each bus once), `scan_buses` (brute force) and `probe_all`
    (walk + probe into a bounded table, `Err(TableFull)` without probing the excess). `memory/vmm.rs`: `map_mmio(phys,
    len)` in the upper half (256 GiB) of the claimed level-4 entry, PCD | PWT + NX (PAT entry 3; `init` fails unless
    it is UC), 2 MiB pages for the 2 MiB-aligned middle of large ranges (virtual ≡ physical mod 2 MiB; split and
    placement are pure functions with a property test), a 4 KiB unmapped gap after each mapping, idempotent for
    ranges inside an earlier one (64 remembered). The xAPIC register page now goes through it (was the WB
    physical-memory window). `kernel/src/pci/`: `init` (BSP, before the APs) maps each MCFG window, `probe_all`s it
    from its first bus into a `'static` table (exact length, ≤ 256 functions, more fails `init`), logs one INFO line
    per function; `devices()`, `find`, `Device::map_bar` (UC, once per BAR, `&'static Mmio` with bounds-checked
    accessors and `Mmio::reg::<T>` handles: checked once, then branch-free volatile `read`/`write`), `enable_memory`,
    `unsafe enable_bus_master` (no IOMMU: every DMA address must be owned memory), read-only `config()` and `unsafe
    config_raw()` (never move a BAR after `map_bar`). The walk is used because a full scan of q35's 256 buses costs
    ~67 ms (8192 MMIO exits) against ~0.7 ms; `init` takes ~7 ms under KVM (mapping plus BAR sizing exits). xtask
    adds to every VM a PCIe root port with `-device nvme,serial=sifr0` behind it (bus 1) on `target/nvme-test.img`
    (64 MiB, created once by atomic rename, `snapshot=on`) and `virtio-net-pci,disable-legacy=on` on user
    networking (xtask checks once that QEMU has `-netdev user`, i.e. libslirp); the boot disk has `bootindex=0`, so
    OVMF no longer tries the NVMe first (single-test VM 2.8–4.7 s → 2.5 s).
    Tests: `crates/pci` 52 host tests over a fake config space with write masks and RW1C status bits (proptests: BAR
    layouts against a model with restore checks, arbitrary capability bytes terminate, walk equals scan on random
    bridge trees, ECAM addresses absolute and distinct; MCFG conversion errors; `probe_all` overflow); kernel
    `#[test_case]`: 19 in `pci/tests.rs` (NVMe 1b36:0010 class 01.08.02 on bus 1 behind the root port 1b36:000c whose
    secondary bus matches, 64-bit power-of-two BAR0, CAP/VS through the UC mapping (VS 1.4.0), the same CAP on every
    core; virtio-net 1af4:1041 class 02.00.00 with caps 1–4 inside memory BARs, `num_queues` 3, VERSION_1; MSI-X inside
    a BAR; host bridge 8086:29c0 at 00:00.0; BARs aligned and disjoint; re-probe restores registers; a boot snapshot
    shows `init` left command and BAR registers as assigned; walk = full scan = raw ECAM scan = table, crossing the
    bridge; a region with start bus 1 reads the real bus 1; `Mmio` bounds at the last byte and `Mmio::reg` handles;
    ECAM and BAR pages UC, NX, outside the window), 7 MMIO tests in `vmm` (idempotence, 2 MiB/4 KiB split against a
    model and a 3000-case property test, gaps, halves, overlap, PAT entry 3 UC on every core), the xAPIC page mapping
    in `lapic`, and expected-panic binaries `mmio_out_of_bounds` and `mmio_unaligned`.
  - Follow-ups: report upstream that the `acpi` crate's `PciConfigRegions::physical_address` (6.1.1) subtracts the
    start bus from the MCFG base (wrong for start bus ≠ 0; we don't use it); the physical-memory window still maps
    MMIO holes below 4 GiB as WB (harmless while nothing accesses them through it, and the MTRRs make them UC; a
    strict fix unmaps or remaps those ranges); AML `SystemMemory` accesses still use the window (RAM or MMIO is
    unknown there); prefetchable BARs could be mapped WC; root buses not reachable from an MCFG region's first bus
    (extra host bridges, `_BBN`) and bridges the firmware left unprogrammed are not enumerated; `update_command` is a
    non-atomic read-modify-write (driver init only); `MAX_MMIO_MAPPINGS` (64) exhaustion is untested; the MAXPHYADDR
    bound is the architectural 52 bits, not CPUID 0x80000008.
### 3.2 DMA memory

- [x] **3.2 DMA memory**: physically contiguous buffers backed by huge pages, giving virtual↔physical addresses, buffer
  pools per core. Tests: alignment, contiguity, pool exhaustion and reuse.
  - Done: new no_std crate `crates/pool` (package `dma-pool`; in the ci no-std build, loom and miri lists, no `unsafe`):
    `SizeClass` (2 KiB `Packet`: a 1514-byte frame + 12-byte virtio-net header; 4 KiB `Block`: an NVMe block, PRP entry
    or PRP-list page), carving of 2 MiB chunks (buffer `i` at `i · size`, so aligned to its size and never across a
    page), `BufId` (core 8 bits, class 2, index 22 in a `u32`), the owner's `Local` (LIFO stack of free indices: the
    most recently freed buffer is the cache-warmest; a fresh chunk is handed out in address order; empty stack →
    reclaim remote frees → grow one chunk up to the cap → `Exhausted`) and the `Shared` part (remote-free stack, chunk
    table, per-buffer lifecycle state). Remote frees: a push-only lock-free stack per (owner, class) linked through a
    per-buffer `u32` array, one Release CAS per free; the owner takes the whole stack with one Acquire swap when its
    own stack runs dry. No ABA and no tag because the owner is the only consumer (a pop-one reclaim would be ABA-free
    too; take-all is the cheaper choice). The head is alone on a 128-byte block, the read-only slice headers on the
    next. Chosen over batching
    through the mesh: a `Drop` can't fail or wait, a full ring would need this fallback anyway, and partial batches
    need a flush hook in the reactor; over per-pair SPSC rings: `N²` rings of `cap` slots each. Costs 4 B per buffer.
    Kernel (`kernel/src/memory/dma/`): `DmaRegion` (power-of-two LLFree block, len rounded to 4 KiB, `RegionAlign`
    4 KiB or 2 MiB, zeroed, freed on drop, `leak` for device timeouts, `view`/`view_mut`/`ptr_at` for `unsafe trait
    DmaPod` types, `phys_at`; `ZeroLength`/`TooLarge`/`OutOfMemory`); `dma::alloc(class) -> Result<DmaBuf, DmaError>`
    (`NotReady`, `Exhausted`, `OutOfMemory` kept apart, per the review checklist, instead of `None`); `DmaBuf` (not
    `Clone`; virt/phys/len/class/owner/id, byte views, drop returns it to its owner, `into_raw` → (phys, id) and
    `unsafe from_raw(id)` on any core). Bus-master contract (`dma` module docs): a live handle's memory may only be
    read by a device; memory a device writes is lent (`into_raw`) or, for a region, touched only through `ptr_at`
    with volatile access. Remote frees find the owner through a static 128-byte-aligned `[AtomicPtr; MAX_CPUS]`
    table; the window offset is cached in `CorePools`. Per-core caps 8 chunks per class (16 MiB, 8192 packets / 4096
    blocks); chunks come from LLFree (`allocate::<Size2MiB>` on the owner core), zeroed once, never returned; `init`
    carves the first chunk of each class, so the first `alloc` does not zero 2 MiB. `dma::init` (after `smp::init`)
    builds each core's ~110 KiB metadata block on that core (one zeroed order-5 LLFree block: `Shared`s,
    `CorePools`, then each array on its own 128-byte block; reached through the new `PerCPU.dma`). Debug builds track
    each buffer's state (`Free`/`Live`/`Lent`) and panic on a double free, a `from_raw` of an id that is not lent, and
    re-entry from an interrupt handler (`busy`). `LLFreeFrameAllocator::deallocate_order` is no longer test-only.
    Tests: `crates/pool` 24 host tests (classes, carving of every slot, id packing, metadata errors, address-order
    carving, exhaustion without calling `grow`, LIFO, `OutOfChunks` recovery, reclaim before growing, exact reclaim
    counts, `phys_of`, state transitions, double free panics, 4-thread remote frees, `Shared` head layout, proptest
    model with live-overlap, carving and count invariants), `tests/stress.rs` (3 freer threads vs an allocating owner,
    every buffer back once), 3 loom models (concurrent gives vs reclaim; a reclaimed buffer is ordered after the
    freer's write: fails with the swap or the CAS weakened to Relaxed); kernel `#[test_case]` 24 in
    `memory/dma/tests.rs` (region order, sizes and
    2 MiB alignment, contiguity by page-table walk and WB memory type, zeroing of recycled frames, LLFree ownership
    and free on drop, views, errors, leak; buffers of both classes across two chunks: alignment, no page crossing, one
    chunk, page-table contiguity, not heap, distinct; LIFO reuse; exhaustion at the cap on the BSP and an AP with no
    heap allocation, then reuse; every core allocates its own; metadata per core, page-aligned, disjoint, heads apart
    from `CorePools`; lend/rebuild round trip; remote frees from every core to every owner at once with exact counts;
    `OutOfMemory` apart from `Exhausted`, a handle dropped on another core, a second `init` refused, `DmaPod`, huge
    alignment, every frame of a region freed; measurements) and the expected-panic binaries `dma_from_raw_twice`
    (`NotReady` before `init`; a second `from_raw` panics in debug) and `dma_from_raw_not_lent`. Measured (KVM
    release, 4 vCPUs): local alloc+free 2.2 ns per pair (2.3 in batches of 256); remote free 29–34 ns per buffer with
    three cores freeing to each owner at once (17 ns least contended), owner reclaim 1 ns per buffer; debug ~86 ns
    local, ~115 ns remote.
  - Follow-ups: chunks are never returned to LLFree (a pool only grows to its cap); no NUMA placement beyond LLFree's
    per-core reservation; `DmaRegion` wastes up to half its block on non-power-of-two sizes (free the tail frames);
    remote frees are one CAS each: the reactor already flushes at the end of every pass (doorbells, 2.3), so a
    freer-side chain batch (link K indices locally, one CAS per chain, flushed at the end of the pass) is a cheap
    option for 4.3 if measurements call for it; an interrupt
    handler that drops a buffer is caught only in debug builds; caps are consts (size them from the queue depths in
    4.3/5.2); the heap-allocator replacement (per-core arenas, the packed `PerCpuSlab` locks) is deferred to 7.1.

## M4 Network and first end-to-end

### 4.1 virtio-net init (single queue)

- [x] **4.1 virtio-net init (single queue)**: feature negotiation, virtqueues, raw frame TX/RX. Tests: ARP reply under
  QEMU.
  - Done: new no_std crate `crates/virtio` (package `virtio-core`; in the ci no-std build and miri lists, not loom):
    `transport` (`CommonCfg` trait, `struct virtio_pci_common_cfg` offsets const-checked against the spec's table,
    3.1.1 steps: `reset` with a caller deadline, `negotiate` (ACKNOWLEDGE, DRIVER, both feature halves, FEATURES_OK
    read back), `disable_config_msix`, `queue_size` (min(device, ours) rounded down to a power of two, 0 = missing),
    `enable_queue` (64-bit addresses low half first, `queue_msix_vector = NO_VECTOR` read back, `queue_enable` last),
    `driver_ok` (status read back), `read_config` (`config_generation` loop), `notify_offset` (checked against the
    capability; multiplier 0 allowed); every failure after the reset sets FAILED), `queue` (`RingLayout`: descriptor
    table, avail, used on its own line, then the driver's slots and free-id stack, all in one zeroed block;
    `SplitQueue` of single-descriptor buffers: LIFO free ids, `push` without publishing, `publish` = one Release store
    of `avail.idx` + `SeqCst` fence + `used.flags` check, `pop_used` loads `used.idx` once per batch (Acquire) and
    validates every entry: `IndexOverrun` past the published count (nothing consumed), `BadId`, `NotOutstanding`,
    `Unpublished` (a pushed descriptor not yet published: a per-slot flag set by `publish`, not a position window,
    which an out-of-order device holding one buffer while newer ones cycle would trip), `BadLen` (token returned);
    `drain_outstanding` after a reset) and `net` (`NetHdr` 12 bytes, feature bits,
    `SUPPORTED = VERSION_1 | MAC | STATUS`, `REQUIRED = VERSION_1 | MAC`, runt padding to 60, receive length rules).
    Kernel `kernel/src/drivers/virtio_net/`: `init` (lazy: boot does not wait for the device; ~0.6 ms under KVM)
    claims the device (`AlreadyClaimed` for a second instance), maps the COMMON/NOTIFY/DEVICE structures (length and
    BAR bounds checked), clears bus mastering, resets, negotiates, sets up queues 0/1 (256 each) in `DmaRegion`s, reads
    the MAC (non-zero unicast, else `BadMac`), enables bus mastering (new safe `pci::Device::disable_bus_master` is
    its counterpart), posts 256 receive buffers, DRIVER_OK, then the first notify. Failures before bus mastering free
    what they allocated (the device cannot have written it).
    `QueuePair` (`Send`, not `Sync`): `receive`/`receive_batch` → `RxFrame` (owns its `DmaBuf`, frame at offset 12;
    refill from the polling core's pool when a quarter of the ring is free or a poll finds nothing), `TxFrame::new`
    (zeroed header, frame written in place), `send` (pads runts, lends the buffer; `TxFull` hands the frame back),
    `flush` (one publish and at most one notify per batch, then reclaim), `reclaim_tx`, `tx_free` (room after
    reclaiming, for a smoltcp `TxToken`), stats (pool shortages counted once per shortage). Device protocol errors
    → `Device(UsedError)` once, then `Broken`. `Drop` resets the device, clears bus mastering and returns every lent
    buffer and both rings, or leaks them if the reset does not complete. Distinct `NetError` variants for retry
    (`TxFull`, `Dma(Exhausted)`), caller bugs (`FrameTooLong`) and device faults.
    Tests: `crates/virtio` 37 unit tests over a strict fake common configuration that models the status/feature
    handshake (QEMU's offer → exactly `VERSION_1 | MAC | STATUS`, missing VERSION_1/MAC, FEATURES_OK refused, reset
    delay and timeout, queue sizes, write order with `queue_enable` last and DRIVER_OK after every queue, sticky MSI-X,
    DEVICE_NEEDS_RESET after DRIVER_OK, generation retries, notify bounds, header/layout sizes), `tests/queue.rs` 23
    tests against a simulated device that reads the rings at spec-computed offsets (publish visibility, NO_NOTIFY, full
    ring, out-of-order and partial completion, LIFO reuse, one `used.idx` load per batch, overrun, bad id, double
    completion, unpublished completion (also across the index wrap, and a long-held descriptor still believed), bad
    length, drain, 16-bit index wrap, a proptest model), `tests/stress.rs` 2 tests (driver and device threads, 2 M
    buffers in release: under miri it catches the `avail.idx` Release or `used.idx` Acquire weakened to Relaxed; the
    notification store-buffering race: removing `publish`'s `SeqCst` fence or weakening it to `AcqRel` fails under miri
    within 10 rounds on seeds 0..6; miri runs 40 rounds); kernel `#[test_case]` 19 in `drivers/virtio_net/tests.rs`: ARP
    request for 10.0.2.2 gets the reply with every field checked (skipping other frames, deadline polling), MAC non-zero
    unicast and equal to the device configuration across a reset, features exactly `VERSION_1 | MAC | STATUS` with
    status `0x0F` and link up, queue sizes and a full receive ring, second instance refused until the first is dropped,
    drop resets (status 0), clears bus mastering and returns every buffer then re-init works, runt padding (a dirtied
    buffer's tail is zero and the descriptor covers 72 bytes; slirp answers), `FrameTooLong`, `TxFull` with the frame
    back and recovery after flush, 768 ARP round trips in batches of 32 (both rings wrap, the receive ring stays full),
    a received frame dropped on another core reaches its owner's remote-free stack, completed transmit buffers return to
    the pool, refill through an exhausted pool (one shortage counted once) and recovery, an injected used-ring violation
    breaks the pair until re-init, a frame outliving the device, refill policy (single free descriptor, every quarter in
    a burst), `tx_free`, and measurements. Measured (KVM release, 4 vCPUs, 4096 60-byte frames in batches of 32):
    transmit 180–290 ns per frame in the driver (`TxFrame::new`, send, flush) and 475–790 ns per frame device-bound
    (until QEMU completed them all; 117–127 notifications in 128 flushes); empty receive poll 3 ns; receive 19–21 ns per
    frame (`receive_batch` with frames waiting, including the refill). 768 ARP round trips needed 1 receive notification
    and 24 transmit notifications.
  - Follow-ups: MSI-X interrupts for an idle core (polled only now; ADR 0003); one queue pair per core with `MQ` and
    the control queue in 4.3 (`QueuePair` is already per-owner; `init` is single-device, single-instance; per-core
    pairs need a `take_queues()`/return split so every pair is back in `VirtioNet` before its `Drop` resets the
    device);
    `EVENT_IDX` and packed rings only if measurements call for them; the notification fence is miri-checked but not
    loom-modelled (no loom model of the device); `fence(SeqCst)` (mfence) could become a locked RMW (`xchg` of
    `avail.idx`) if profiling shows it, once the miri fence-mutation test is shown to still catch a weakened one;
    a device that bus-masters before `init` claims it (firmware-left bus mastering on an unclaimed device) is not
    stopped (enumeration does not clear it); a failed `init` after bus mastering whose reset times out leaks its
    rings; `RxFrame` → `TxFrame` reuse of a buffer for echo replies is left to 4.2.
### 4.2 smoltcp adapter + TCP echo

- [x] **4.2 smoltcp adapter + TCP echo**: E2E over QEMU user networking with hostfwd. Tests: E2E echo.
  - Done: smoltcp 0.14 in the kernel only (`default-features = false`, `medium-ethernet`, `proto-ipv4`, `socket-tcp`,
    `socket-tcp-reno`; no `alloc`/`log`; its const configuration stays at the defaults, set by features if ever needed).
    `kernel/src/net/`: `device::NetDevice` (the smoltcp `Device` over the 4.1 `QueuePair`, owning the `VirtioNet`):
    `receive` reserves the reply's transmit descriptor first (`tx_free`; `None` otherwise, counted in `rx_held`) and its
    `RxToken` owns the `RxFrame` (smoltcp reads the frame in the DMA buffer, after the 12-byte header);
    `TxToken::consume` takes a `TxFrame` from this core's pool, smoltcp writes into it, `send` queues it; one `flush`
    per pass publishes (one notification at most); a frame with no pool buffer is written to a scratch buffer and
    dropped (`tx_no_buffer`; tokens cannot fail); a queue-pair error is kept (`error()`) and stops the adapter.
    Capabilities: Ethernet, MTU 1514, checksums `Both` (software), `max_burst_size` `None` (the 256-buffer receive ring
    holds more than a 64 KiB window, so smoltcp need not clamp its window). `announce` sends an ARP request for the
    gateway straight to the device and watches for the reply (slirp learns our MAC from it). `net::Stack`: device,
    `Interface` (our MAC, 10.0.2.15/24, default route 10.0.2.2, seed from RDRAND with 10 retries or the TSC, `Instant` =
    TSC clock in µs) and a `SocketSet` over per-core `StackMemory` (8 socket slots, 64 KiB receive and transmit buffer
    each, 1 MiB; one heap allocation per core on first use, reused by later stacks; a second stack on a core is `Busy`;
    sockets are removed before the claim is released). `Stack::poll` is one bounded pass: at most 64 frames through
    `poll_ingress_single`, the `App` (socket handlers) when a frame arrived, the stack is dirty (the app did something,
    egress sent something, the owner touched the sockets) or a deadline is due, egress (`poll_egress`, at most 64
    rounds) under the same condition, one flush, then `poll_at` recomputed only if something happened; deadlines are
    smoltcp's `poll_at` and the app's own `App::poll_at`. Reactor: `reactor::DevicePoll` + `set_device_poll` /
    `take_device_poll` (a `Box<dyn DevicePoll>` per core; `Occupied`, `InPoll` from inside the device's own poll,
    `NoDevice`, `NotReady`): polled once per pass, last in the batched part (after the tasks, so what they queue goes
    out in the same pass), and a core with a device never sleeps (its `sleep` returns at once); cores without one pay
    one `Cell` load per pass. `net::Served` (stack + app) is the `DevicePoll`. `net::echo`: 6 sockets listening on port
    7, Nagle and delayed ACK off, keep-alive 15 s, timeout 60 s; per socket and pass a pure `step` (listen again when
    closed, echo `min(received, room, 16 KiB)`, close in CLOSE-WAIT once drained): `peek_slice` into a bounce buffer,
    `send_slice` (fits the room), then dequeue exactly what was queued (no byte lost; one bounce copy because smoltcp
    cannot lend a socket's two buffers at once); a connection with bytes waiting that changes nothing for `STALL` (60 s,
    as long as the retransmission timeout) is reset (a peer gone with both windows at zero is otherwise kept alive by
    window probes; a live client that stops reading that long is reset too). `Echo::new` checks for room first and
    removes what it added if it fails. Socket access is lent, never handed out as `'static`: `App::poll` gets a `&mut
    SocketSet<'_>` and the owner uses `Stack::with_sockets` / `with_context_and_sockets` (closures over any lifetime) or
    the read-only `sockets()`, so no `tcp::Socket` borrowing this core's buffers can outlive its stack (the next stack
    reuses them); the drop removes whatever is left in the set. Errors are distinct: `Busy`, `NoMemory`, `NoSocket`,
    `Device`, `NoArpReply` (the ARP watch is stopped then), `NoCoreSlot`, `Listen`, `Reactor`. `reactor::block_on` from
    inside a device poll panics (it could never sleep and, on an AP, spun for ever). The stack counts its passes with
    input and their time from the pass start to the flush (one TSC read more on those passes only); the echo server
    prints `echo: report: …` once traffic stopped for 500 ms (the serial port never delays a reply), and the e2e reads
    it to log the guest's share of a round trip. `main.rs` always runs `echo::serve_forever` on the BSP after `init`:
    device, stack, echo, announce (waits up to 2 s for the gateway's reply), `set_device_poll`, prints `echo: listening
    on 10.0.2.15:7`, then `block_on(pending)`. xtask: `QemuOptions::hostfwd` (adds
    `hostfwd=tcp:127.0.0.1:PORT-10.0.2.15:7` to the existing `-netdev user`), `qemu::Service` (a VM that runs until
    killed: output collected by reader threads, `wait_for(marker)`, stopped with SIGTERM (SIGKILL after 5 s) and reaped
    on drop; QEMU runs under `timeout --foreground --kill-after=5 <boot timeout + 300 s>`, so a killed xtask cannot
    orphan it, and Ctrl-C reaches it through the terminal's process group), `image::build_logged`, and `cargo xtask e2e
    [--timeout <secs>]` (new): builds the release image, picks a free port (bind 127.0.0.1:0, release; another port if
    QEMU reports the forward failed, 3 tries), waits for the marker, then from the host: a small echo; 2000 round trips
    of 32 B; 1 MiB of seeded xorshift bytes written and read at once with the FIN right behind the last byte,
    byte-exact; 4 waves of 5 connections echoing 64 KiB each at once; a client that sends 128 KiB, checks the first
    echoed KiB and closes with the rest unread; all 6 server sockets held open at once (fails if a socket leaked); a
    reconnect after a close. Connections are opened one at a time, each proven by echoing a probe byte (slirp listens
    with a backlog of 1: connects at once overflowed it and cost 1 s SYN retries); one the guest refused (all sockets
    busy) is retried for up to 30 s, counted in the log. `ci` gets an `e2e` stage: the release image is built in
    `kernel-builds`, the stage runs next to the QEMU pool (its own VM, not counted against the pool's slots) and must
    report its served connections. Command table for CLAUDE.md: `cargo xtask e2e` = "build the release image, boot it
    with 127.0.0.1:<free port> forwarded to the guest's echo server (10.0.2.15:7), run the host checks; logs RTT and
    throughput" (option `--timeout <secs>`: wait this long for the marker); `ci` adds the `e2e` stage.
    Tests: kernel `#[test_case]` 29 in `net/tests.rs` (adapter: capabilities, receive token in place, transmit tokens in
    place with one flush per batch, exact lengths up to the MTU and nothing queued above it, a full ring refuses tokens
    and a `TxFull` inside a token only drops and counts, an empty pool drops into scratch, a held frame is not lost, a
    full-MTU frame both ways; stack: smoltcp resolves the gateway and a connect to closed host port 1 is reset in order
    (frame tap), announce, a missing ARP reply ends the watch, RX budget per pass, smoltcp's and the app's deadlines
    drive passes without input, a device fault stops the adapter and a new stack starts clean, memory claims (one per
    core, `NoMemory` released), sockets run out and come back, an app removing sockets does not break the drop,
    `remove_socket`, a failed `Echo::new` leaves no listener, passes with input record their time; echo settings,
    `step`, `stall`, clock and seed, idle pass cost), 7 in `net/echo/tests.rs` (the echo app against smoltcp clients on
    a simulated wire and fake clock: tiny buffers, bounce-sized chunks, empty connections, more clients than sockets,
    the `STALL` reaper end to end, a vanished peer, idle and slow readers never reaped), 2 in `reactor/tests.rs`
    (busy-polling AP next to a sleeping one, `Occupied`/`NoDevice`; the BSP's `block_on` polls the device, `InPoll`);
    own-entry-point `device_poll_not_ready` and expected-panic `block_on_in_device_poll` (on an AP); xtask unit tests:
    e2e 8 (free ports, failed-forward detection, percentiles, seeded payloads, the guest report's format, constants
    shared with the kernel, `open`/`echo_on` against host servers), qemu (hostfwd argument, marker search, a service's
    kill and reap, `timeout` wrapping: the command ends at its lifetime on its own and when the service stops), ci (e2e
    build and summary line).
    Measured (KVM, release guest, debug xtask client, the final `cargo xtask ci` run with every stage in parallel): idle
    stack pass with the echo app 20 ns (debug 50 ns); E2E small round trip median 173 µs, p99 266 µs (a quiet machine:
    median ~99 µs, p99 ~254 µs); of that, the guest's own pass (first frame taken to flush) averages 11.6 µs over the
    run's 4122 passes with input (6.9 µs on the quiet run; the mean includes the bulk passes of up to 64 frames, max 424
    µs), so slirp and the host stack take the rest (logged, not asserted); 1 MiB echoed in 24 ms under ci load (8.7 ms
    quiet, ~115 MiB/s each way); an `e2e` run takes ~4.5 s after the build (the marker after ~2.3 s, the checks ~0.5 s,
    then up to ~1 s for the guest's report after 500 ms idle).
  - Stack fix (after 0c36558): `cargo xtask run` (debug) double-faulted on the BSP: `serve_forever` reserved 115 KiB of
    stack in debug (55 KiB release) moving `Stack`/`Echo` (with a 16 KiB bounce buffer and a 1.5 KiB scratch frame
    inside) by value, on the bootloader's 80 KiB default stack, and `e2e` booted only the release image. Now the large
    buffers live on the heap (`net::zeroed_array`, allocated zeroed in place), so `Stack` is 1176 B, `Echo` 304 B,
    `Served<Echo>` 1480 B (kernel test asserts ≤ 2 KiB each); the setup runs in its own `inline(never)` frame
    (`echo::start`, 13 KiB debug / 4.6 KiB release, released before the reactor loop) and `serve_forever` keeps 328 B
    (debug) under the loop for ever. `BOOTLOADER_CONFIG.kernel_stack_size` = `AP_STACK_SIZE` (128 KiB): every core has
    the same stack. `xtask/src/frames.rs` reads every function's prologue (`llvm-objdump` from `llvm-tools-preview`,
    inline stack probes included) and fails any kernel build (`build`, `run`, `e2e`, `ci`) with a frame over 16 KiB
    (largest now: 12.4 KiB, the IDT's `Once` init in debug). `cargo xtask e2e` and the `ci` stage boot the debug and the
    release image at once (debug: RTT median ~170 µs, 1 MiB in ~30 ms, guest pass mean ~66 µs; e2e wall time ~5.7 s,
    about unchanged in ci). Open: `cargo xtask run` killed by SIGTERM (not Ctrl-C) leaves its QEMU running, now a
    busy-polling guest at 100% of a host CPU; bind it to the parent's life like `e2e`.
  - Follow-ups: one queue pair, stack and device poll per core (4.3; `Stack` is already per core and refuses a second
    one); the slirp/smoltcp half-close interaction: after the peer's FIN, slirp (BSD-derived) sets FIN again on every
    ACK until its FIN is acknowledged, and smoltcp's acceptability test (RFC 9293, FIN not counted) drops those segments
    with their ACK field, so data still in flight waits one RTO (1 s; seen in about one of five half-closed 64 KiB
    echoes before the client was changed to close after the echo); Linux peers send plain ACKs (check with tap in 4.3,
    report upstream if it shows there); libslirp 4.9.1 aborts QEMU (`soread: Assertion 'buf_len != 0' failed`) when a
    client stops reading until every buffer between it and the guest is full, so the e2e mid-stream client is bounded to
    128 KiB and the `STALL` reaper is tested end to end only on the simulated wire (`net/echo/tests.rs`), not over
    slirp; the e2e's port-retry loop (another port when QEMU cannot bind the one picked) is untested (needs a
    port-picker hook); measure the worst pass time with a device on every core (4.3); `EVENT_IDX` (4.1) if the transmit
    notification cost shows in profiles (an instrumented run sent 2457 notifications for 7797 frames: about one per pass
    that sent); RX budget, egress rounds and socket counts are consts (size with 4.5/4.6 benchmarks); the echo bounce
    copy (16 KiB per socket per pass) goes away with in-place parsing in 4.5; the BSP busy-polls forever in the normal
    boot (fine for a dedicated VM, ADR 0003; MSI-X for idle cores is a 4.1 follow-up); `NetDevice` keeps the first
    queue-pair error but nothing restarts the device yet.

### 4.4 `crates/resp`

- [x] **4.4 `crates/resp`**: zero-copy RESP2/RESP3 parser and encoder. Tests: host unit, proptest round-trip, fuzz
  target (deferred to `cargo xtask fuzz`).
  - Done: new no_std crate `crates/resp` (package `resp`; no dependencies, no `unsafe`; in the ci no-std build list, not
    loom/miri). Parser: `parse(input, &Limits, scratch, argv: &mut [Arg]) -> Result<Parsed, ProtoError>` (`Parsed` is
    three words), stateless and restartable: `Incomplete { min_len }` (nothing consumed; the request needs at least
    `min_len` bytes, e.g. the whole frame once a `$len` header is in, so a large bulk string is parsed once, not once
    per segment), `Command { argc, consumed }` (arguments in `argv[..argc]`), `Empty { consumed }` (`*0`, `*-1`, blank
    inline lines). Every decision depends only on the bytes up to it, so a prefix gives `Incomplete` or the whole
    input's result. `Arg`: a byte range of the input or (top bit) of the scratch buffer, read with `Arg::get(input,
    scratch)`; offsets rather than slices so the caller reuses one array (1024 for MSET/DEL) across requests with no
    per-call memset (an array of slices would tie it to one request's scratch borrow, and a by-value `[&[u8]; 1024]` was
    a 16 KiB result). The input must be contiguous: 4.5 linearizes a request that wraps its receive ring, keeps
    `max_frame` ≤ that buffer and treats `min_len` > capacity as an error. Multibulk (Redis `processMultibulkBuffer`):
    header lines end at the first `\r` (within `max_inline`), counts and lengths parsed like `string2ll` (no `+`, no
    leading zeros, no `-0`, ≤ 20 bytes, i64 overflow checked per digit), count > `i32::MAX` invalid, ≤ 0 empty; bulk
    data is a range of the input; a fast path for 1–18-digit canonical headers falls back to the general path for
    anything else. Inline (`processInlineBuffer` + `sdssplitargs`): the `\n` (or a NUL: error) among the first
    `max_inline` bytes, one `\r` stripped, C `isspace` between tokens, unquoted tokens end at space/tab/CR/LF only,
    quotes may start mid-token, `\xHH` and `\n\r\t\b\a` in double quotes, only `\'` in single quotes, a closing quote
    followed by non-space or an unterminated quote is `unbalanced quotes`. Arguments that are one run of input bytes
    (unquoted, or quoted without escapes) are input ranges; others are unescaped into the caller's scratch buffer, back
    to back (`max_inline` bytes always suffice). `ProtoError`: one variant per Redis message with its exact `Protocol
    error: ...` text (`ExpectedDollar` maps CR/LF to a space like Redis, other non-printable bytes to `?`), plus
    SifrDB's `ExpectedCrlf` (Redis skips two bytes unchecked), `TooManyArgs` (`max_args` or `argv.len()`), `FrameTooBig`
    (`max_frame`, checked on announced lengths with checked arithmetic) and `ScratchTooSmall` (caller bug); the caller
    replies `-ERR <text>` and closes. `Limits::DEFAULT`: 16 MiB bulk, 1024 args, 64 KiB inline (Redis
    `PROTO_INLINE_MAX_SIZE`), 32 MiB frame (Redis: 512 MiB / 1 GiB query buffer). RESP3 streamed types (`$?`, `*?`) are
    protocol errors. Encoder: `Encoder::new(&mut [u8], Proto)`, each call writes one whole element or nothing (`NoRoom {
    needed }` = the element's size), `Overflow` for sizes beyond `usize` (RESP2 map of more than `usize::MAX / 2`
    pairs), `mark`/`rollback` for aggregates; simple/error reject CR/LF (`InvalidText`), integers formatted on the
    stack, bulk, streamed bulk (`bulk_header(len)`, `raw` chunks, `bulk_end`), null/null_array, array, boolean, double,
    big number (validated `-?[0-9]+`), bulk error, verbatim (`len` counts `fmt:`; the format must be 3 bytes without
    CR/LF/`:`), map, set, attribute, push. RESP2 forms (from Redis behaviour, to verify E2E in 4.5): null → `$-1` (`*-1`
    for `null_array`), bool → `:1`/`:0`, double, big number and verbatim → bulk (verbatim without `fmt:`), bulk error →
    simple error, map → flat array of `2n`, set and push → array, attribute → `NotInResp2`. Doubles (`format_double`,
    one function): `nan` for every NaN, `inf`/`-inf`, otherwise core's shortest round-trip `Display` (`1.0` → `1`,
    `-0.0` → `-0`, never an exponent; ≤ 352 bytes): valid RESP3 and read back exactly, but not byte-identical to Redis's
    `fpconv_dtoa` for very large or small magnitudes, where Redis uses an exponent. Tests: 55 host tests: `num` 4
    (string2ll accept/reject table, integer digits vs core, double texts, extreme doubles read back without the
    fallback); `parse` 1 differential proptest (4096 cases: the header fast path against `line_end` + `parse_i64` with
    signs, leading zeros, 1–21 digits, odd line ends and `max_inline` 1..25; it fails with the line-limit check removed
    or the 18-digit cap raised to 19); `tests/parse.rs` 31 (zero-copy ranges, `argv` reused across requests, 1024
    arguments with the result size pinned, binary bulk with CR/LF/NUL, `$0`, `*0`/`*-1`, canonical-number table for both
    headers, overflow lengths, `$-1`, `expected '$'`, CRLF strictness, `min_len` at each prefix of a request,
    pipelining, every limit incl. the fast path's line limit and 18/19 digits, argument capacity, zero limits, inline
    whitespace/quoting/escapes/mid-token quotes/unbalanced cases, a `\x41` escape split at every byte, NUL, inline size,
    scratch, exact error texts); `tests/encode.rs` 9 (exact bytes of every type in both versions, CR/LF, big-number and
    verbatim-format rejection, a 1 MiB bulk streamed through a 16 KiB buffer decodes as one, RESP2 map count overflow,
    `NoRoom` at every short size leaves the buffer untouched, rollback, a nested RESP3 reply decoded); `tests/prop.rs`
    10 proptests (512 cases each: multibulk round trip, every split point with honest hints, a pipelined mixed stream
    fed in random chunks honouring `min_len`, exact `consumed`, arbitrary bytes and protocol fragments under default and
    tight limits: no panic, progress, prefixes agree with the whole, `Incomplete` holds up to `min_len`; inline quoting
    round trip with bare/single/double/mid-token styles and random escapes; random reply trees encode and decode back
    (strict test-only RESP3 decoder in `tests/common`) in RESP3 and RESP2 forms; all-or-nothing under random buffer
    sizes; doubles read back bit-exact). Mutation checks (each fails the suite): bulk CRLF checking only the CR; the
    fast header accepting `\r` without `\n`; no per-digit overflow check; no `i32::MAX` count bound; no closing-quote
    check; the fast path ignoring the line limit; `min_len` one too high (caught by the pipelined-stream and soup
    properties); no frame check; run concatenation across a skipped quote (inline property); inline too-big at a wrong
    size (three properties). Measured (host, release, `tests/bench.rs`, ignored by default): with a 1024-slot `argv`:
    parse `SET key value` 9.1 ns, `GET key` 7.1 ns (multibulk; 12–16 ns before the fast path), `GET key` inline 12 ns;
    encode a 64-byte bulk reply 5.4 ns, `+OK` 2.9 ns.
  - Follow-ups: a fuzz target for `parse` and the decoder side when `cargo xtask fuzz` lands; RESP2 fallbacks and
    `HELLO` switching verified E2E against redis-cli in 4.5/M8; a `-ERR` writer for `ProtoError` (Display into the
    encoder; CR/LF sanitizing of client text in errors) and request linearization over the receive ring in 4.5; Redis's
    unauthenticated multibulk limit (`*` > 10 before AUTH) when AUTH exists; inline parsing rescans the line on every
    partial arrival (bounded by `max_inline`).

### 4.5 In-memory KV + commands

- [x] **4.5 In-memory KV + commands**: per-core hash table, string command dispatch, cross-shard forwarding over rings,
  `crates/shard`. Tests: E2E with redis-cli for every supported command.
  - Done: two new no_std + alloc crates (in the ci no-std list). `crates/shard` (no dependencies): `KeyHasher`
    (wyhash-style, seeded per boot from RDRAND), `owner(hash, cores)` (multiply-shift on hash bits 24..56, clear of
    hashbrown's bucket bits and its 7 control bits), and the command table `command::{COMMANDS, lookup, CmdError,
    ErrText}` with Redis's exact error texts (unknown command/subcommand with the 128-byte argument cut and CR/LF mapped
    to spaces, wrong arity, not an integer, overflow, syntax, OOM, NOPROTO). `crates/kv` (`hashbrown` 0.17 without
    default features, the one new dependency): `Store` (a `HashTable<Entry>` keyed by the caller's hash, fallible
    allocation everywhere, per-store byte accounting `entry_cost` = fixed overhead + `heap_cost(key)` + `heap_cost(value
    footprint)`, where `heap_cost` rounds allocations above the 2 KiB slab sizes up to the power-of-two block the buddy
    heap really takes, so the cap bounds real memory; only growth past the cap is refused, with Redis's `OOM` text),
    `Value` (one allocation: header `{refs, len, cap}` + bytes; owner-only non-atomic reference count; `lend()` gives a
    `Loan`, writes to a lent value copy on write) and `Fifo` (offset bookkeeping of a ring arena freed in allocation
    order). Kernel `kv` (`kernel/src/kv/`): one store per core (24 MiB cap each), `execute(op, args)` on the owner;
    remote commands are mesh requests of kind `KV`. A key of up to 40 bytes travels inside the message (the owner hashes
    it again, a few ns); everything else a request lends (values, longer keys, multi-key lists, a large ECHO argument)
    is copied into memory the connection owns and reaches only through raw pointers: a 32 KiB per-connection arena
    (allocated on first use, carved FIFO; a request that finds it full stays in the socket until earlier ones retire),
    or for larger requests a block of their own (a linearized request's buffer is handed over as that block, no second
    copy; one such request per connection at a time). So no pointer into smoltcp's receive ring is ever lent (smoltcp
    retags the whole ring mutably on every receive): requests are dequeued at parse time, which also reopens the TCP
    window sooner. The reply payload carries the `Outcome` (OK, nil, integer, error, a value of up to 32 bytes copied,
    or a `Loan` for larger values, streamed zero-copy from the owner's memory into the transmit buffer with
    `bulk_header`, then given back in `KV_RELEASE` messages, 5 loans per message, from a queue that never grows past its
    reservation). `server`: 16 sockets on port 6379 (echo stays on 7; `MAX_SOCKETS` 8 → 24), served on the BSP. Each
    connection parses in place (a request that wraps the ring end is linearized into a `lin` buffer reserved with room
    for its records), keeps up to 16 requests in a slot queue and writes replies from the head only (per-connection
    order across cores); multi-key DEL/EXISTS and DBSIZE/FLUSHALL fan out to every owner and sum. In-flight requests are
    bounded per core by credits ((PENDING − 8) / (cores − 1)) and per connection and core by a quarter of that; the
    server starts each pass at the next connection; a `Blocked` bitmask per connection keeps one connection's requests
    to one core in order. A dead connection sends nothing more (unsent requests are dropped), waits for the sent ones,
    then relistens; one whose owner never answers stays out of service, counted (`stuck`) and logged after 60 s. Limits:
    values up to `MAX_VALUE` (8 MiB − 33 KiB) and requests up to `MAX_FRAME` (8 MiB − 32 KiB), so the request buffer and
    the stored value each fit one 8 MiB buddy block; a longer value gets `-ERR Protocol error: invalid bulk length` at
    its `$` header and the connection closes. Protocol errors reply `-ERR Protocol error: ...` and close; HELLO 3 gets
    NOPROTO (RESP2 only); HELLO's `id` is a per-connection counter. Commands: PING, ECHO, QUIT, SELECT, COMMAND (+ DOCS,
    COUNT), GET, SET [NX|XX], GETSET, DEL, EXISTS, INCR, DECR, INCRBY, DECRBY, APPEND, STRLEN, DBSIZE, FLUSHALL. `xtask
    run --redis <port>` forwards a host port to 6379. The serial `kv: report` line adds the server's own pass time and
    stuck drains.
  - Tests: host: `shard` 6 unit (pinned hashes, every byte matters, seed changes owners, spread over 1..=64 cores, owner
    monotone, independence from the table bits) + 9 command-table tests (incl. a proptest over arity and error texts);
    `kv` 11 unit (incl. buddy-block charging) + 3 proptests against a `BTreeMap` model (loans held across writes,
    colliding hashes, a tight cap) + a deterministic loan/write interleaving run under miri (Stacked and Tree Borrows) +
    `Fifo` (a unit test and a proptest against a model: ranges never overlap, a refusal only when no allowed gap fits).
    Kernel (`kv::tests`, 23, an in-memory `Pipe` instead of a smoltcp socket): commands run on the owner core,
    concurrent requests to every core, pipelined order across cores, a 4 MiB value through small buffers, requests
    across the ring end (split at every byte), OOM over a core's cap and on the connection's buffers, protocol error
    replies and closes, dead connections (drain, keep their memory until answered, send nothing unsent, loans returned
    after a reset mid-reply), every command and its errors, no allocation on any core on the warm request path, credits
    exhausted on a busy core and a full reactor table, fairness between connections hammering one core, fan-outs
    interleaved with single-key commands, loans surviving writes, requests leaving the ring at once and lending owned
    copies (the ring overwritten while the owner is busy), a full arena holding requests back and a 40 KB request
    getting its own block, and a value one byte over the limit refused at its header. E2E (`xtask/src/redis.rs`, both
    images, real `redis-cli` 8.0.5, needs `redis-tools`): a transcript of the commands and their exact output incl.
    errors, commands on stdin, `--pipe` with 20000 commands, pipelined order, a 4 MiB value via `-x`, the largest value
    (`MAX_VALUE`) via a raw client and one byte more refused at the header, protocol-error closes (incl. QUIT), clients
    vanishing mid-pipeline, 2000 GET round trips and 100k pipelined commands; 119 checks per image. The Redis stage adds
    ~1.4 s (release) and ~2 s (debug) to each image's e2e run (about 6 s each now; the two images run in parallel).
  - Measured (KVM, 4 vCPUs, slirp): e2e release GET median 148–168 us, p99 276–377 us, pipelined SET/GET on one
    connection 670–810 k commands/s over several runs (debug: 160–245 us median, 300–400 k/s); echo RTT median 127–146
    us in the same runs. The server's own time per active pass is 1.2 us mean in release (18 us debug; `kv: report`), so
    the ~20–40 us a GET adds over an echo is not server CPU: it is the extra wake of the owner core and the mesh round
    trip (the BSP polls for the reply across passes) plus host and slirp noise. Copying lent arguments into the arena
    (instead of lending ring bytes) did not move these figures beyond run-to-run noise (before: GET 148 us, 671 k/s); a
    SET of the largest value (8 MiB) takes ~150 ms end to end through slirp (7 MiB before: 125 ms), its request buffer
    handed over without a second copy. redis-benchmark (release, manual, before the copy): ~100 k req/s with `-c 8`,
    ~1.0–1.26 M req/s with `-P 16`. Kernel tests: the 4 MiB round trip 82 ms (release).
  - Follow-ups: values above ~8 MiB need per-core arenas or a non-buddy large-object allocator (7.1); the 16 MiB
    `Limits::DEFAULT` stays the parser's default but the server uses its own `LIMITS`. hashbrown's `inline-more` is off
    (no default features). The server runs on the BSP only until 4.3 (multiqueue) spreads connections. SET options
    (EX/PX/KEEPTTL/GET), more commands, full `COMMAND`/`HELLO` replies and RESP3 in M8. Untested: the socket-level
    smoltcp path in kernel tests (covered by e2e only), the 60 s stall reaper and the stuck-drain log, the release
    queue's full path, and OOM on the arena's own allocation.

### 4.6 Benchmark setup

- [x] **4.6 Benchmark setup**: `cargo xtask bench` (redis-benchmark), Redis baseline in a Linux guest with the same VM
  shape; writes `bench/baseline.json`.
  - Done (xtask only): `xtask/src/bench.rs` boots the release image with a Redis forward, pre-fills 100k keys (64 B
    values, so GETs hit) and runs `redis-benchmark --csv --precision 3` over PING_MBULK/SET/GET × 1/8/12 clients ×
    pipeline 1/16 (3 attempts per case; a case failing all 3 is an error). Clients stop at 12 because the server has 16
    sockets and redis-benchmark's CONFIG probe and the previous case's closing connections hold some (a test keeps
    clients + 4 ≤ `KV_SOCKETS`). The CSV header was checked against the live guest. Results go to
    `target/bench/latest.json` (schema 1: VM shape, accel, CPU, commit, `sifrdb` and `redis` sections) and are
    compared with `bench/baseline.json` (throughput −10 %, p99 +20 % flagged; an error only with `--strict`).
    `--repeat <n>` keeps per-metric medians and `--save-baseline` writes the baseline (keeping its redis section).
  - `--redis-baseline` (`xtask/src/redis_guest.rs`): downloads Debian 12 genericcloud (sha512-checked against
    SHA512SUMS, cached under `target/bench/`), prepares a qcow2 overlay once with cloud-init NoCloud (seed served by a
    small HTTP server in xtask: redis-server from apt, bind 0.0.0.0, no persistence, io-threads 1, unattended-upgrades
    off; reused while a stamp of image hash + user-data matches) and boots it with `-snapshot`. Same VM shape and NIC as
    SifrDB (q35, 4 vCPUs, 4 GiB, KVM `-cpu host`, virtio-net on slirp); differs in SeaBIOS and a virtio-blk disk. It
    runs the same matrix and stores Redis 7.0.15's figures; plain `bench` then prints SifrDB/Redis ratios per case.
  - Measured (KVM, slirp, medians of 3, committed as the baseline): SifrDB is ahead on PING everywhere (1.8–10×) and
    on most unpipelined SET/GET (1.0–3.4×), and behind on pipelined SET with 1 and 8 clients (0.46–0.77×) and GET c1
    P16 (0.98×); p99 is lower in 15 of 18 cases (×0.29–0.89), higher only for c12 P16 SET/GET (×1.11). The figures are
    dominated by slirp: single runs of the same case vary 2–4× on both sides, and 200–1100 ms maxima are SYN
    retransmits in slirp. Treat the baseline as a coarse guard until 4.3 moves benchmarks to a tap device; refresh it
    then.
  - Found on the way: WSL2's mirrored networking mode makes connects to closed localhost ports hang instead of being
    refused (fails `net::tests::smoltcp_resolves_the_gateway_…`) and makes slirp reset bursts of new host connections
    before they reach the guest; the dev machine uses NAT mode. A release-only unused import in
    `kernel/src/memory/dma/pool.rs` (ci's clippy runs debug only) was fixed.
  - Follow-ups: rerun the baseline over tap after 4.3; pipelined SET trailing Redis is the first target for perf work
    (M9; perf-analyst once the network is not the bottleneck); memtier is not installed (redis-benchmark only); a
    release-profile clippy run in `ci` would catch release-only warnings.

### 4.3a Tap networking, single queue

- [x] **4.3a Tap networking, single queue** (4.3 split into 4.3a and 4.3b with the author, 2026-12-15): the guest on
  a host tap device, its address from fw_cfg, `run`/`bench --net tap`.
  - Done: `scripts/tap-setup.sh` (run by the author with sudo after every WSL restart) creates `sifr0`: a persistent
    multi-queue tap owned by the user, host 10.0.3.1/24, guest 10.0.3.2, no bridge/NAT; it refuses to recreate a
    device with queues attached. New no_std crate `crates/netcfg`: parses `<address>/<prefix> <gateway>` with address
    class checks on both (no loopback, multicast, broadcast, network or own address as gateway; no leading-zero
    prefixes), unit tests plus a proptest round trip. The kernel reads it from fw_cfg `opt/sifrdb/net`
    (`drivers::fw_cfg::read_string`, shared with the test filter) in `kernel/src/net/config.rs`; no file means slirp's
    10.0.2.15/24 via 10.0.2.2, so tests, ci and e2e are unchanged; a bad file panics at boot with the reason (falling
    back to slirp addresses on a tap would give a server that looks up but can't be reached), checked by two
    `harness = false` binaries (`net_config_bad`, `net_config_oversize`) booted with their own fw_cfg file. xtask:
    `--net user|tap` for `run` and `bench` (refused elsewhere); tap opens `sifr0` with `queues=2` (Linux refuses a
    single-queue open of a multi-queue tap; QEMU disables the second), `vhost=on` when `/dev/vhost-net` opens; one VM
    at a time via an flock on `/tmp/sifrdb-sifr0.lock` (host-wide, released by the kernel if xtask dies) plus a check
    that no queues are attached (an orphaned QEMU); failures get a hint naming the setup script. bench records
    `vm.net`/`vm.vhost` and each Redis section's own network (`redis.guest.vm`); runs on another network than the
    baseline flag nothing, and Redis figures are only used for ratios and kept on `--save-baseline` when measured on
    the same network. The Debian guest gets a netplan file (DHCP plus static 10.0.3.2/24) so `--redis-baseline` works
    on either network.
  - Measured (KVM, tap + vhost, one serving core, medians of 3, saved as `bench/baseline.json`): no retried cases,
    max latency ≤ 2 ms on both sides (slirp: 200–1100 ms spikes). SifrDB/Redis 7.0.15 throughput: PING 1.43–1.66×,
    pipelined SET c8/c12 1.33×/1.77×, the other SET/GET cases 0.76–0.98× (GET c8 P16 lowest); p99 lower in every case
    (×0.52–0.99). Unpipelined c1 runs are bound by the round trip (~5k req/s on both).
  - Follow-ups: 4.3b spreads connections over all cores (only the BSP serves today); GET c8 P16 at 0.76× is the
    first single-core target (M9).

### 4.3b Multiqueue

- [x] **4.3b Multiqueue**: one virtio-net queue pair, smoltcp stack and server set per core on the same IP; tun
  automq steering with vhost (no RSS); misdirected frames forwarded to the owner over the mesh.
  - Done: `crates/virtio` negotiates `CTRL_VQ | MQ` when offered (MQ only with CTRL_VQ), reads `max_virtqueue_pairs`
    (config offset 8), lays out receiveqN = 2(N−1), transmitqN = 2(N−1)+1, controlq = 2·max pairs (virtio 1.2 §5.1),
    and has a control queue (`ctrl.rs`, one command in flight, 2-descriptor chain, device-written ack). The driver
    (`virtio_net::init_multi`) enables N = min(cores, max pairs) pairs with `VQ_PAIRS_SET` after DRIVER_OK (bounded
    wait; no answer or a broken control queue → reset and one pair) and hands pairs out to cores (`take_pair` /
    `return_pair`, each with its own notify address and RX buffers from the owning core's DMA pool). New no_std
    `crates/steer`: frame classification (Ethernet/IPv4/TCP, IP options, fragments, truncation, ARP), a symmetric
    4-tuple hash (murmur fmix), owner = hash scaled to N (multiply-shift), frames packed into one mesh word, a
    `FrameQueue`. Each core runs its own `Stack` + Echo + KvServer on its pair (APs started with `run_on`; a failed
    start stops the ones already serving and gives the pair back). Before smoltcp sees a frame, the device checks its
    owner and forwards it over the mesh (`net/forward.rs`, kind `NET_FRAME`; the DMA buffer moves without a copy and
    goes back to its pool by remote free; bounded per pass, dropped and counted when the inbox is full); ARP replies
    are copied to every core so each learns the gateway. A core transmits only on its own TX queue, so tun learns the
    flow from the SYN-ACK on: in steady state only first segments and segments after tun's flow expiry are
    forwarded (bench: 3–11 forwarded frames per core against 8k–254k received). Reports gain a `net: core N` line
    (frames in, TCP steered out, ARP copies out, forwarded in, dropped, connections). KV credits/PENDING stay per
    core pair; no wait-for cycle with every core a server and an owner (documented in `kv`). Slirp offers no MQ, so
    ci's VMs keep one pair on the BSP; `virtio_net_mq` (harness = false) boots `mq=on` on user networking (QEMU offers
    MQ with one pair there) and checks `VQ_PAIRS_SET`, refusals (`ACK_ERR`) and every status mapping. xtask: tap
    gets `queues=4,mq=on,vectors=10` (the Redis guest the same NIC); `e2e --net tap` checks 48 connections over 4
    cores and that 16 connections idle past tun's flow expiry still work (TCP-only steering counter); ci's `e2e-tap`
    stage runs it, skipped with the reason when `sifr0` is missing or busy (the claim is held through the boot).
  - Tests: 11 virtio-core (control queue byte-exact commands, refusals, no answer, wraparound; miri), steer unit
    tests and proptests (owner exact at every edge, symmetry, truncation), forward tests (three APs at once, budget
    cutoff, inbox full while TX is full, refused pair handed back), device drop with a pair out, `serve_on` to the
    wrong or a missing core; 8 mutation checks all caught. A forward test that failed under TCG (AP asleep with frames
    sent while the mesh was detached) now wakes the AP. `echo::start`'s AP loop moved into its own frame (debug
    frame 17.6 KiB > the 16 KiB budget).
  - Measured (KVM, tap + vhost, perf-analyst, same-day A/B, PING req/s): single queue (HEAD) c12 P16 763k, c1 p50
    0.143 ms; multiqueue 4 vCPUs 548k, 0.159 ms; multiqueue 2 vCPUs 900k, 0.135 ms. Regression at 4 cores: every
    core busy-polls (`reactor::sleep` returns at once while a device poll is registered), so 4 vCPU threads and 4
    vhost threads run at 100 % under nested KVM; it starts with the third spinning vCPU; pinning does not help; a
    hlt with a nap timer does not either (KVM's 200 µs `halt_poll_ns` keeps the host thread spinning). Spread is not
    the cause (all 8 connections on core 0 measured the same), nor is forwarding. The committed tap baseline (1.20M)
    is not reproducible (same-day HEAD 763k) and is left unchanged until the idle fix.
  - Follow-ups: 4.3c adaptive idle (spin briefly, then the RX queue's interrupt and hlt; needs an ADR next to 0003),
    then re-baseline over tap; if that does not recover throughput, an option to serve on fewer cores (2 cores: 900k).
    Untested: `serve_on`'s leak after a call timeout (it would poison the BSP→AP call slot for later tests). A tap boot
    stalled in OVMF once (3 retries all stalled); 3 later runs and ci passed.

### 4.3c Adaptive idle

- [x] **4.3c Adaptive idle** ([ADR 0009](decisions/0009-adaptive-idle-interrupts-while-idle.md), amends 0003): idle
  cores stop busy-polling; device interrupts only while a core is idle.
  - Done: MSI-X (`crates/pci/src/msix.rs`: control/entry encoding, the x86 MSI message, physical/fixed/edge, APIC IDs
    ≤ 254 else the pair stays polled, Vector Control reserved bits kept; `kernel/src/pci/msix.rs`: table mapping,
    enable with every entry masked, disable on teardown). virtio-net: RX queue N gets entry N aimed at its core's LAPIC
    (`queue_msix_vector`; NO_VECTOR read back → polled), TX/control/config get none; `QueuePair::arm_rx_interrupt`
    re-aims the entry when a pair changes core; a static `LIVE_INSTANCE` keeps a pair of a dropped device from
    arming (it could re-aim the next device's entry). `DEVICE_VECTOR` 0x32 only counts and EOIs. Reactor:
    `DevicePoll` gains `arm` / `has_pending` / `disarm` (`DeviceSleep`); after `IDLE_SPIN` (1 ms, from 50 µs / 200 µs /
    1 ms A/B: shorter spins cost single-client SET up to 40 %) without work, `sleep` arms (clear
    `VIRTQ_AVAIL_F_NO_INTERRUPT`, SeqCst fence, paired with QEMU's/vhost's `smp_mb` before reading the flag; no
    EVENT_IDX), announces, re-checks (incl. the used ring, the forwarded-frame inbox and past deadlines), `sti; hlt`,
    and disarms on wake. Busy cores never arm. `Stack::arm` wakes at the earliest smoltcp/app deadline; a past
    deadline calls the sleep off and retries after one pass. Counters: halts, device wakes, spurious wakes and the
    reasons a sleep was called off, in the `net: core N` line; e2e-tap fails if a core never halted.
  - Found on the way: the KV server did not re-listen a socket in the pass whose drain emptied a dead connection (it
    waited for the next ingress, which was the next SYN, answered with RST); hidden while cores busy-polled, 23/30
    resets in a connect churn with adaptive idle, now 0/30 and 1/100 (HEAD's level; the server has no listen backlog,
    so `connect_served` in the e2e retries a reset connect and logs the count). `bench` drove 12 connections from one
    redis-benchmark thread, which was the limit (99.7 % CPU) while the guest was not saturated: it now passes
    `--threads 4` to both servers (part of the setup tag, like the network), and each case runs ~4 s (with threads,
    redis-benchmark stops on a 250 ms tick, which understated short cases by up to 50 %).
  - Tests: MSI encoding (proptest), entry offsets at the largest table, the interrupt store-buffering race on
    long-lived threads (300k rounds; removing the fence is caught, also by miri), lost wake-ups around the arm point
    (synthetic device on an AP, the real NIC on the BSP and on an AP, 300–1000 rounds; KVM, TCG, xAPIC), busy cores
    never arm, a past deadline, spurious interrupts after disarm, doorbell + device interrupt together, re-aiming a
    pair BSP → CPU 1 → BSP, a stale pair after its device was dropped (bug found by the test-engineer, fixed), arming
    with no RX buffers or a broken pair, teardown + init leaves every entry masked, a pipeline cut on a sleeping core
    re-listens every socket; 8 mutation checks all caught.
  - Measured (KVM, tap + vhost, redis-benchmark `--threads 4`, medians of 3, saved as `bench/baseline.json`):
    idle host CPU of the QEMU threads 410 % → 0 %. SifrDB/Redis 7.0.15 throughput ≥ 1.0 in all 18 cases: PING
    1.21–1.57×, unpipelined SET/GET 1.00 (c1) to 1.53× (c12), pipelined SET 1.37× (c1), 2.93× (c8), 3.24× (c12),
    pipelined GET 1.06–1.69× (c12 P16: 600k vs 355k); p99 lower in 16 of 18 cases (×0.31–0.95), higher for
    unpipelined c1 SET/GET (×1.26/1.35: a request forwarded to a sleeping owner core pays a doorbell IPI and a
    wake). Same-day single queue (c38f6dd) with the same client settings: SET c12 P16 218k, GET c12 P16 228k
    (multiqueue 2.6–2.9×).
  - Follow-ups: EVENT_IDX (kicks are 50–100 % of TX frames under load: vhost drains fast and re-enables notifications;
    saves guest CPU, not client-bound numbers); spare listeners / a listen backlog; c1 latency to a sleeping owner (a
    longer spin for cores that own keys, or polling the mesh briefly before arming); miri now takes ~170 s (the
    stress tests): trim under `cfg(miri)`; a stale pair that passes the `LIVE_INSTANCE` check just as another core
    drops the device and re-inits could still write the entry (teardown-with-pairs-out only, not a production path);
    the arm path for an APIC ID above 254 is tested only at the entry level.
  - Gate: `ci --full` (end of M4) passed 14/14; one earlier `ci --full` run failed one host test that could not be
    identified (the host-test stage prints only to the terminal and the output was cut); 6 standalone runs, the
    stress tests 15× under full CPU load and the next `ci --full` passed. Follow-up: log the host-test stage to
    `target/xtask-logs/` like the other stages.
  - Also fixed before the commit: two threaded stress tests in `crates/virtio/tests/stress.rs` hung instead of failing
    when an assertion failed on the driver side (the other thread waited for ever; found as a 2-hour-old stuck run of
    a mutation check): a `StopOnDrop` guard sets the stop flag on every exit, panics included, and every wait checks
    it; checked by injecting a failing assertion (fails in 0.00 s).

## M5 NVMe

### 5.1 Controller init

- [x] **5.1 Controller init**: reset/enable, admin queue, Identify controller and namespace; polled.
  - Done: new no_std crate `crates/nvme` (package `nvme-core`, no `unsafe`): register offsets and fields (CAP, VS,
    CC, CSTS, AQA, ASQ/ACQ, doorbells with DSTRD), the disable / enable / shutdown sequences over a `Registers` trait
    (32-bit accesses; CAP checks: NVM command set, MPSMIN 0, MQES ≥ 1), submission/completion entries and the status
    field, SQ/CQ indices with the phase tag, Identify Controller / Namespace / active-list parsing with validation
    (LBADS 9..=12, no metadata, NSZE ≥ 1 and the size fits in a u64, SQES/CQES, overflow-safe MDTS). Kernel
    `drivers/nvme`: finds the controller by class 01.08.02, maps BAR0, records memory decode and restores it on
    teardown, `Admin` (claim, region, reset, admin queues of min(32, MQES + 1) entries) and `Controller` (enable,
    one admin command in flight, Identify, shutdown via CC.SHN, reset, then free). DMA safety: every error after a
    doorbell marks the controller broken; a command's buffer is kept (`lent`) and given back only after a confirmed
    reset with bus mastering off; without a confirmed reset the admin queues and the buffer stay leaked. PRP1
    alignment is a real check. `init` probes the controller last and shuts it down again (tests and 5.2 claim a
    reset controller); every boot-probe wait is cut at `BOOT_PROBE_BUDGET` (10 s, logged) so a hung controller
    cannot delay the network by more. The spec research was from memory: every offset was checked against QEMU's
    `include/block/nvme.h`; two QEMU behaviours were wrong (a refused enable sets CSTS.CFS rather than leaving RDY 0
    silently; IOSQES/IOCQES are not checked at enable).
  - Tests: 44+ host tests (a fake controller modelled on QEMU's `nvme_write_bar`/`nvme_start_ctrl`, ring proptests
    against a simulated device, queues of 2–4096 entries over phase wraps, every status code, CAP values to refuse,
    Identify edge values: truncation, NSZE 0/huge, LBADS 8–13, FLBAS index vs NLBAF); 28 QEMU tests (Identify
    fields vs QEMU's configuration: serial `sifr0`, VID 0x1b36, 64 MiB / 512 B namespace, active list [1]; init /
    drop / init, every core, a bad opcode → Invalid Opcode + DNR, a real CSTS.CFS during a command, a timeout and an
    unconfirmed reset (test hook `FAIL_NEXT_RESET`) leaking what the device may write, the boot probe leaving the
    controller reset), on KVM, release, xAPIC and TCG; 8 mutation checks, 7 caught, 1 equivalent. Measured: init
    ~2 ms, Identify 60–170 µs (KVM).
  - Also in this commit (tooling): sequential `ci`/`check` stages (fmt, clippy, host tests, …) now log to
    `target/xtask-logs/<pid>/<stage>.log` and a failure names the log. That found the unidentified host-test flakes
    from 4.3c/5.1: `e2e::tests::free_ports_are_bindable_and_vary` (another parallel test could take the released
    port; now any of 5 fresh ports must bind again) and `redis_guest::tests::the_seed_server_answers_over_tcp` (the
    seed server recorded the request after answering; now before). 0 failures in 60 runs of the xtask tests
    (before: about 1 in 30).
  - Follow-ups: 5.2 keeps the probed `Controller` alive and hands it to the per-core queue setup (Set Features
    Number of Queues before creating I/O queues, CQ before its SQ); DSTRD ≠ 0 is tested only on the host;
    `ShutdownTimeout` only on the host fake.

### 5.2 Per-core I/O queues

- [x] **5.2 Per-core I/O queues**: one NVMe I/O SQ/CQ pair per core, polled reads and writes, a block-device trait,
  an LBA range per core.
  - Done: `crates/nvme` gains builders for Set Features Number of Queues, Create/Delete I/O CQ/SQ and Read / Write /
    Flush (byte offsets checked against QEMU's `nvme.h`), PRP setup (`prp.rs`: PRP1, PRP2 or one list page, ≤ 513
    pages, offset rules), and `io.rs`: queues granted, MDTS split into whole pages, per-core LBA ranges and a command
    ID tracker. The kernel keeps the probed controller running (5.1's boot probe no longer shuts it down) and
    `drivers/nvme/storage.rs` sets up one queue pair per core from the BSP (Set Features first, CQ before its SQ,
    QSIZE `IO_ENTRIES` 64 capped at MQES + 1, PC = 1, IEN = 0; teardown deletes the SQ before its CQ), queue memory
    from the owning core's pool, installed with `run_on`. `drivers/block.rs`: the `BlockDevice` trait;
    `drivers/nvme/io.rs`: per-core `IoQueue`, its device poll and the `Io` future (splits at MDTS). The reactor
    holds a fixed set of device slots per core (`DeviceSlot::{Net, Storage}`), armed Storage first so busy I/O never
    churns the NIC's MSI-X; a core with I/O in flight never sleeps (`has_pending`, `arm` answers `Busy`); the long
    idle spin (`IDLE_SPIN`) applies only to cores with a NIC, storage-only cores use `IDLE_POLL`. A full queue parks
    the task in a room list (`TASKS + 16` entries, allocated with the queue) woken when command IDs free up.
    DMA rules as in 5.1: buffers and PRP list pages of a broken queue stay lent until a confirmed reset, else leak.
    A missing NVMe or failed queue setup does not stop the network; a core that fails to install keeps working
    without a disk.
  - **On-disk layout (decision recorded here, no ADR yet, author 2026-12-16):** the namespace is split into equal
    contiguous ranges, one per core with an I/O queue pair, each a whole number of 1 MiB (`RANGE_ALIGN`); the
    remainder at the end is unused. Each core does I/O only inside its own range (checked before submission). The
    per-core WAL and LSM layout inside a range is decided in M6/M7; an ADR may follow then.
  - Tests: host unit tests and proptests (an independent PRP walker modelled on QEMU's `nvme_map_prp`; PRP at 2, 3,
    512, 513 pages and 514 refused; MDTS split boundaries; command IDs over 200k commands; tracker + rings never
    overflow; ranges disjoint/aligned/in bounds for odd sizes and core counts; fewer queues granted than asked; 64
    pairs). QEMU (46 nvme tests + reactor/net): every core writes and reads back its own range at once (1 block to
    over MDTS), placement checked from the BSP independently of the driver, out-of-range refused, LBA past the
    namespace → LBA Out of Range + DNR, Flush, 3× queue depth, a block rewritten while read always reads whole,
    teardown/restart, stop with I/O in flight, an I/O timeout or a real CSTS.CFS breaking only that queue, a
    future dropped in flight, a failed install on one core, a dead instance's queue never rings, an unconfirmed reset
    leaking the I/O rings, a full queue waiting for room, net + storage on one core both progressing, a
    storage-only core taking the short idle spin; KVM, release, xAPIC, TCG. 8 mutation checks, all caught.
  - Measured (KVM release, 4 KiB, one core): QD1 write 151 µs, read 137 µs; QD16 33.7k / 33.5k IOPS (before the
    waiter list and arm-order fix: 194/180 µs, 24.5k/23.2k). QEMU-bound: a bare Identify takes 88 µs. TCG: QD1
    ~205 µs, QD16 21.9k IOPS.
  - Network unchanged or better with the two-slot reactor: `bench --net tap --repeat 3` against the 4.3c baseline,
    every case 0 to +42 % throughput and p99 0 to −48 % (partly host variance; the baseline is not re-saved).
  - Follow-ups: NVMe MSI-X while idle (ADR 0009; today a core with no I/O in flight sleeps on the NIC or timers
    only, which is enough while I/O is always started by a request); a command in flight during an unconfirmed reset
    (its page leaks for good, untestable without breaking the pool-cap test); a grant of fewer queues than cores is
    tested on the host only; persistence across a reboot needs the image without `snapshot=on` (M6 crash tests).

## M6 WAL and durability

### 6.1 `crates/wal`

- [x] **6.1 `crates/wal`**: record format (CRC32C, LSN), group commit writer, recovery. Tests: host unit, torn-write
  and corruption cases, fuzz the decoder.
  - Done: a new no_std crate `wal` (no allocation; tier medium). `crc.rs`: CRC32C (Castagnoli), software
    slicing-by-8 plus an SSE4.2 path in inline `asm!` (`crc32 r64` / `crc32 r8`), picked by the caller after CPUID
    (`unsafe fn Crc32c::sse42`; `#[target_feature(enable = "sse4.2")]` is refused on `x86_64-unknown-none`).
    `format.rs`: `Config` (sector size 512/4096, region and batch sizes in sectors, a `log_id` seeding every sector
    CRC so an older log in the same region is not taken for corruption), `Position`, sector headers. `writer.rs`:
    group commit over two alternating caller-provided buffers, one batch in flight; records appended during a write
    go to the next batch; the durable position advances only on `complete`; `release(Position)` frees slots up to
    a durable batch boundary. `recover.rs`: `recover` scans from a start `Position`, calls back per record, and
    returns the next position, the oldest sector and `pad_through`.
  - Format (little-endian; full layout in `crates/wal/src/lib.rs`): every sector has a 32-byte header (magic
    `SWAL`, version, flags, `used`, `seq`, `batch_off`, `batch_len`, `prev` = CRC of the previous sector, a chain, and
    its own CRC); sector `seq` lives at slot `seq mod region_sectors` (circular-ready; reuse needs M7 checkpoints).
    Records (16-byte header: LSN, length, record CRC) run as one stream over a batch's sectors and never cross
    batches. Each batch is padded to a sector boundary and a written sector is never rewritten, so a torn write can
    only hit the unacknowledged batch. Deviation from the plan: no per-sector FIRST/MIDDLE/LAST fragment headers
    (recovery never resyncs past a bad sector, so they would carry nothing).
  - Recovery rules: a batch counts only if every sector checks out (magic, seq, `batch_off`/`batch_len`, chain,
    CRC); a torn batch is dropped whole, never a prefix. A bad batch followed by valid sectors of a later batch
    within a look-ahead window of 2×`batch_sectors` is `Corrupt` (with its position) rather than a silent truncation;
    stale sectors from an older lap or log end the log. After a torn write the writer's first batch pads over the
    leftover sectors (`pad_through`): defense in depth, as `batch_off`, `batch_len` and the chain already reject them.
    Recovery may use a larger `batch_sectors` than the writer did. Starts and LSNs near `u64::MAX` are range-checked
    at entry (`Config::start_ok`, `RecoverError::Start`, `ConfigError::Resume`); `append` returns `LogFull` at the
    LSN limit.
  - Tests: 11+ unit tests, recovery scenarios (torn at every sector and mid-sector, bit flips, stale laps, region
    wrap with a two-run batch torn on either side, later-batch corruption, oversize recovery batch, starts at the
    limits), 7 proptests at 1024 cases (any append/seal/complete/release sequence recovers exactly; torn tails return
    exactly the acknowledged batches; bit flips never give a wrong record; random bytes never panic or loop; starts
    near `u64::MAX`). Miri on unit + scenario tests (the crate is not in ci's miri list: its only `unsafe` is the CRC
    instruction). 3 deliberate breaks (chain check, padding, later-batch check) all caught. Reviewed by one
    `code-reviewer`; one fix round.
  - Measured (host, release, `cargo test -p wal --release --test bench -- --ignored --nocapture`), software / SSE4.2:
    CRC 4 KiB 2.9 / 14.8 GB/s; append 64 B record 31.6 / 10.2 ns, 1 KiB 373 / 70 ns; seal 64 KiB batch 23 / 4.9 µs;
    recovery 1.3 / 3.3–5.7 GB/s.
  - Follow-ups: the cargo-fuzz target for the decoder (with `cargo xtask fuzz`); damage to the last batch can't be
    told from a torn write and is truncated silently until M7 checkpoints; computing the record CRC during the copy
    (one pass less per byte) if 6.2 profiling shows CRC cost; the kernel's DMA-page buffers are tested in 6.2.

### 6.2 WAL in the kernel

- [x] **6.2 WAL in the kernel**: a WAL per core on NVMe, wired into SET/DEL; acknowledge after the write is durable.
  Tests: QEMU, plus E2E restart keeps the data.
  - Done: `kernel/src/kv/wal.rs` (module docs hold the full design): a log per core in its LBA range, group commit
    by a committer task per core, recovery at boot before the server listens. Every KV write is logged (SET and its
    NX/XX forms, GETSET, INCR/DECR family, APPEND, DEL, multi-key DEL, FLUSHALL), not only SET/DEL. Redo records in
    `crates/kv/src/redo.rs` (physical: INCR/GETSET/SETNX log the resulting value; APPEND logs the appended bytes;
    nothing is logged when nothing changed); `crates/kv/src/logged.rs` appends the record before applying
    (append-before-apply: a refused append changes nothing). Mesh replies can be deferred (`reactor::Reply::Later`).
  - Author's decisions (2026-12-22): a durability switch, fw_cfg `opt/sifrdb/wal` = `on`|`off` (xtask `--wal`, default
    on); `bench` boots with the WAL off and keeps comparing with persistence-off Redis (`params.sifrdb_wal`); a
    durable comparison (Redis `appendfsync always`) waits for M7's log reuse. Until then a full log answers
    `-ERR WAL full` and changes nothing; the NVMe test image grew from 64 MiB to 1 GiB (sparse, 256 MiB per core).
  - On-disk layout (recorded here, no ADR yet): each core's range starts with a 1 MiB header area whose first page
    is the superblock (`crates/wal/src/superblock.rs`: magic, version, core index and count, range blocks, block
    size, key-hash seed, log id, WAL region; CRC32C); the rest is the core's log, 4 KiB log sectors. The key-hash
    seed lives on disk so keys route to the same owner after a reboot. Boot decision (`superblock::decide`): all
    blank → format; all valid with this geometry and one seed → recover; some valid and the rest blank (a format
    interrupted by a crash or a failed core) → finish the format after checking the formatted logs are empty;
    anything else (corrupt, other geometry, no NVMe) → refuse: nothing written, the KV server doesn't start.
  - Durability gate: every reply executed on a core, reads included, is tagged with that core's last appended LSN
    and released only when the durable LSN reaches it: nothing a client sees can be lost; with nothing pending a
    reply goes out at once. Remote replies wait in a per-core queue allocated once (`(cores-1) * PENDING` entries,
    which it can't exceed); backpressure (`Busy`: the batch is full while one is in flight) leaves a local request in
    the socket and queues a remote one unexecuted, later requests behind it. Durable = written, then Flush (QEMU's
    controller reports a volatile write cache). An I/O error stops the core's log for good: every held and later
    reply from that core gets `-ERR WAL I/O error` until a restart recovers. Writes over several cores (FLUSHALL,
    multi-key DEL) are atomic per core, not across cores (documented, tested). With the WAL off the cost is one
    load and branch per command and per reply.
  - Tests: QEMU (`kernel/src/kv/tests/wal.rs`, debug/release/TCG): every write command survives a restart on every
    core; replies wait for durability, local and remote, including a pipeline over all cores released out of order;
    remote and local backpressure; log full; an I/O error with replies held (no `+OK` escapes, loans returned); a
    torn batch on disk padded over and recovered twice; replay over the memory cap refused; superblock decisions,
    refusals that write nothing, an interrupted format finished; a full mesh ring on the answer path; fan-out writes
    per-core atomic. Host: redo proptest (log replay equals the live store), decoder on random bytes, superblock
    decisions, miri on a deterministic model run. E2E (`xtask/src/e2e_restart.rs`): writes through redis-cli on a
    private persistent image, SIGKILL of QEMU, reboot, 510 keys read back exactly. 8 mutation checks, all caught.
    One review and one fix round (resumable format, per-core atomicity, a stranded-requests path, DelMany reserve).
  - Measured, WAL on (slirp, release, SET 64 B): c1 P1 1437 rps / p99 1.42 ms; c1 P16 9984 / 2.31; c12 P1 6437 /
    3.43; c12 P16 49 900 / 4.06 (WAL off on the same path: 2528, 28 506, 19 976, 199 203). Bound by QEMU's write
    plus flush per batch. WAL off over tap (`bench --net tap --repeat 3` against the 4.3c baseline): every case 0 to
    +44 % throughput and p99 0 to −43 % (partly host variance after a WSL restart; baseline not re-saved); SifrDB at
    or above Redis in all 18 cases, SET c12 P16 4.59×.
  - Follow-ups: log reuse needs M7 checkpoints (until then a full log refuses writes); FUA writes instead of write +
    Flush when the controller has no volatile cache or to save a command; a durable bench against Redis `appendfsync
    always` after M7; the failed batch's DMA pages stay with the dead log until a restart; NVMe MSI-X while idle
    (a core waiting on its WAL batch spins with I/O in flight, from 5.2); 6.3 crash loop.

### 6.3 Crash tests

- [x] **6.3 Crash tests**: kill QEMU during writes, reboot, verify that nothing acknowledged was lost. Tests: E2E crash
  loop.
  - Done: `xtask/src/e2e_crash.rs` (module docs: loop, oracle, replay), run inside `cargo xtask e2e` (3 iterations,
    random seed, in parallel with the other checks; ~21 s) and on its own with `--crash-iterations <n>` and
    `--seed <u64>`. One private persistent NVMe image (`qemu::PersistentImage`, shared numbering with the restart
    check, deleted on drop, stale ones swept), release image, WAL on. Each iteration: boot, 4 writer threads over raw
    RESP (pipelines 1–24; SET of versioned values up to 1 MiB, INCRBY, APPEND, DEL, multi-key DEL; keys on every
    core), SIGKILL at a random moment, reboot on the same image, verify, continue on top. Boot kills land before the
    logs, mid-format (anchored on a new kernel line `kv: writing the superblocks of {n} cores`, retried until a kill
    lands inside the format window), during recovery (n of 4 cores started) or after listening; when the busiest log
    passes 1/8 (`ROTATE_AT`, const-asserted headroom) a fresh disk replaces it.
  - Oracle: each key belongs to one writer; after a reboot its value must equal the last acknowledged state or that
    state with a prefix of the unanswered ops applied in order (nothing older, nothing never sent, no torn or
    reordered value); a reply counts as acknowledged only when read whole and matching, also when read after the
    kill. After verification the model takes the observed state. `-ERR WAL full` / `-ERR WAL I/O error` fail the run.
  - Coverage asserted, not only logged: runs of 20+ iterations kill the first boot mid-format, retry the last kill
    until it lands in recovery, and fail without at least one recovery kill, one finished format and with any write
    kill that had nothing in flight; the summary prints kills per phase.
  - Tests: 21 host tests (each op's rules, prefixes, rejections; fake servers that lose an acknowledged SET, APPEND,
    DEL or INCRBY, caught 20/20; a later op applied without the one before; WAL errors mid-pipeline; a reply cut by
    the crash; a reply read after the crash flag; phase and retry tables). Reviewed by one `code-reviewer`; one fix
    round (format-kill anchoring and phase counts, write timer after the first ack, a failed reboot keeps its serial
    log).
  - Runs: 162 iterations on 5 seeds before the fix round, then 30 iterations with seed 11 (6.2 s each): 2 kills in
    recovery, 2 mid-format (both finished on the next boot), 3 before the logs, 2 after listening; 53 084 commands
    acknowledged of 53 948 sent, 921 unanswered at the kills (532 of them applied); no acknowledged write lost.
  - Also: the flaky `reactor::tests::two_device_slots_on_one_core_are_polled_and_armed_together` (failed 2 of 6
    full runs on 6.2's commit) fixed: its last check read a poll count once after a cross-core call, which can be
    answered after the pass's device poll, and the core could then sleep; it now keeps the storage deadline on and
    waits up to 2 s for new polls.
  - Limits and follow-ups: SIGKILL tests a process crash (QEMU's writes already handed to the host survive); a power
    loss that tears or drops unflushed writes is covered only by the kernel tests' torn batches (a host-side
    "drop unflushed writes" mode, e.g. a QEMU block filter, is a follow-up); the host cannot check that one
    multi-key DEL's keys on the same core went together; TCG not run.

## M7 LSM engine

### 7.1 Memtable

- [x] **7.1 Memtable**: ordered skiplist per core, allocated from an arena. Tests: host unit, proptest against
  `BTreeMap`.
  - Author's decisions (2026-12-23): 7.1 is the host crate only; it goes into the kernel in 7.3 (with flush,
    manifest and recovery). Replacing the kernel heap allocator is a separate task, roadmap 7.1b.
  - Done: a new no_std crate `memtable` (`crates/memtable/src/lib.rs`; no dependencies). A skiplist per core,
    single writer (no locks, no atomics), nodes in a bump arena of fixed chunks from an `unsafe trait ChunkSource`
    (with `footprint`, so the cap counts the allocator's rounding; `Global` on the host, the kernel's own in 7.3);
    entries over a quarter chunk in their own blocks; everything freed on drop. One entry per key: value or
    tombstone, plus the newest LSN (a lower LSN on overwrite is a debug assertion). A value that fits its old slot is
    overwritten in place; `garbage` counts overwritten bytes and unused slot tails. API: `insert`, `delete`, `get`
    (`Lookup::{Value, Deleted}`), ordered `iter`, `range`/`seek`, `len`, `bytes_used`, `garbage`, `freeze` →
    `Frozen` (read-only, for the flush). Errors: `Full` (freeze and start a new memtable), `NeverFits` (the write
    exceeds the cap even alone: don't retry), `OutOfMemory`, `TooLarge`; a refused write changes nothing (also not
    the height RNG). Lookups and iterators borrow the memtable, so safe code can't hold one across a write
    (`compile_fail` doctests).
  - Design deviations: heights p = 1/2, at most 24 levels (head 384 B, ~2 links per node); every link carries the
    next key's first 8 bytes, so a search step that doesn't advance never touches the next node, and a lookup whose
    level-0 prefix differs answers "absent" without opening it (1M-key gets 1.57 → 1.04 µs, ~10 B more per entry).
  - Tests: 20 unit tests, 2 proptests against a `BTreeMap` model (generous and tight caps, chunk sizes 256/264/520/
    4096, a power-of-two-rounding source; `NeverFits` and `Full` checked against a fresh memtable), a
    freeze-at-every-`Full` stress test, 2 `compile_fail` doctests; miri under Stacked and Tree Borrows (in ci's miri
    list). 4 mutation checks caught. One review (no blockers; the unsafe code checked sound), one fix round
    (`NeverFits` instead of an endless `Full`, lookups without the extra node visit, RNG untouched on refusal).
  - Measured (host, release, 16 B keys, 64 B values, random order; `cargo test -p memtable --release --test bench --
    --ignored --nocapture`): 100k keys insert ~280–300 ns, get ~270–330 ns (BTreeMap ~250–315); 1M keys insert
    0.9–1.0 µs, get 1.04–1.23 µs, with 50 % absent keys the same (BTreeMap 0.8–0.95 µs); hashbrown 13–29 ns per get.
    145 B per entry for 80 B of data; iteration ~0.5 GB/s at 1M (BTreeMap 3.4 GB/s: nodes sit in insertion order).
  - Notes for 7.3: GET should keep a hash index next to the memtable (hashbrown is ~35× faster for point lookups
    than any ordered structure); values are overwritten in place, so they can't be lent across cores like
    `crates/kv`'s refcounted values: GET copies into the reply, or overwrites stop being in place; an
    InlineSkipList-style node layout (tower at negative offsets, header + key + value contiguous, as in RocksDB)
    would put the level-0 step and the key compare on one cache line and speed up iteration.

### 7.1b Kernel heap per core

- [x] **7.1b Kernel heap per core**: replace `buddy-slab-allocator` with per-core arenas and support values above
  ~8 MiB. Tests: QEMU, allocation stress on every core, bench.
  - Author's decision (2026-12-23): our own per-core heap; `buddy-slab-allocator` and `ax-kspin` removed. Problems
    it solves: one fixed 64 MiB heap shared by all cores while the KV stores may charge 24 MiB each; no block above
    ~8 MiB; a spin lock per allocation, with the per-core slab locks packed into shared cache lines.
  - Done: a new no_std crate `heap` (`crates/heap`: `percore.rs` the allocator, `remote.rs` the remote-free stack,
    `lib.rs` classes, `footprint`, the `Source` trait and design docs). 44 size classes from 16 B to 64 KiB (25 %
    steps, waste under 20 % above 64 B; 40/48/56/64 KiB in multi-unit spans), slabs in 2 MiB chunks from LLFree on
    demand; the owner core allocates and frees without a lock or an atomic RMW; a free from another core goes onto
    the owner's lock-free remote-free stack (one consumer swaps the whole stack: no ABA; blocks in flight still
    count as used, so their span is never released), drained on alloc and before the reactor sleeps (a core without
    a reactor never collects). Blocks above 64 KiB are page runs from LLFree by order (up to order 14, 64 MiB), with
    a per-core LIFO cache of runs for orders 4–8 (at most 4 per order, 2 MiB per core; a remote large free goes to
    the freeing core's cache); empty spans and chunks go back with hysteresis (spare chunks), `trim` empties all.
    Re-entry (an allocation from an interrupt handler) panics in every build (0.2–0.4 ns per pair). Alignments above
    2 MiB get null. Kernel: `memory/heap_allocator.rs` (`GlobalAlloc`; no bootstrap heap: GS is set before the heap
    on every CPU, earlier allocations get null), `cpu::current_cpu_index`; test builds keep per-core allocation
    counts and live bytes, a live-run table and a refuse switch (`live::Unrecorded` turns them off for measurement).
    `kvstore::heap_cost` uses `heap::footprint`; the KV caps no longer exceed the heap; `MAX_VALUE` could rise to
    ~16 MiB − 33 KiB under today's 24 MiB cap (not changed).
  - Tests: host 26+ unit tests, a proptest model, a 4-thread stress (cross-thread frees racing span release; fails
    rather than hangs), 3 loom models, miri (Stacked + Tree Borrows); QEMU: blocks of 16 and 64 MiB, cross-core frees
    on every core at once (also TCG), memory back to LLFree after a burst, an idle core collects remote frees, every
    core at `MEMORY_CAP` at once, refusal and recovery, exact counts, every alignment up to 2 MiB and 8 MiB at 2 MiB,
    realloc across classes and paths across cores, `alloc_zeroed` on reused dirty runs, an allocation from an
    interrupt handler panics (`kernel/tests/heap_reentry.rs`). 8 mutation checks caught. One review (no blockers),
    one fix round, then two test races found by ci fixed (the burst test reused a handoff slot across phases; a WAL
    test bounded a wait by 200 passes, which the faster heap ran through: now a time bound). Miri time cut (kv lib
    509 → 3.4 s, heap 217 → 44 s).
  - Measured (QEMU, KVM, release, without test bookkeeping), alloc+free pair, old → new: small, one core ~22 → 3.4–4.7
    ns; small, 4 cores at once 45–180 → 3–9 ns; 4–32 KiB, 4 cores 520 → 4–9 ns; cross-core free 55–70 → 33–50 ns;
    128 KiB–1 MiB one core ~17 → 4.8 ns, 4 cores 450–930 → ~5 ns; 4 MiB (uncached) ~43 ns. `bench --net tap --repeat
    3` (WAL off) against the 4.3c baseline: every case 0 to +55 % throughput, p99 −5 to −50 %; SifrDB at or above
    Redis in all 18 cases, SET c12 P16 5.01×.
  - Follow-ups: the 44 remote heads share cache lines (contention between classes); kv `tests/redo.rs` takes 164 s
    under miri (a coarser cap step under miri); `MAX_VALUE` may rise; real LLFree exhaustion is simulated only; a
    core collects its remote frees only when it goes to sleep, so frees that arrive after it fell asleep wait for its
    next wakeup (found by 7.3b-ii's test-engineer).

### 7.2 SSTable

- [ ] **7.2 SSTable**: data blocks, block index, bloom filter. Tests: host unit, fuzz the decoders.
  - Author's decisions (2026-12-24): large values live in the table (a block of several pages), no value log; cargo-fuzz
    is task 7.2b, 7.2 covers the decoders with proptests over random, structured and mutated bytes; two new crates:
    `crates/crc32c` (`wal`'s `crc.rs` moved unchanged; `wal` re-exports `Crc32c`, the kernel is unchanged) and
    `crates/sstable` (no_std + `alloc`, `forbid(unsafe_code)`; depends on `crc32c` and `shard` for `KeyHasher` as the
    bloom hash). Tier medium. Kernel integration is 7.3.
  - Format (full layout in `crates/sstable/src/lib.rs` and `footer.rs`; little-endian, magic `SIFRSST\x01`, version 1):
    4 KiB pages; data blocks, then the index block, the filter, the footer page. Block = LevelDB-style entries
    (`shared`, `unshared`, `tag` varints: tag 0 a tombstone, `len + 1` a value; key suffix; value), zero padding, then a
    trailer at the block's end (restart array, count, entry end, CRC32C). Readers accept any block of whole pages;
    packing is writer policy: a small entry (one that fits a page alone) joins the current block if its page count
    holds, else it spills into one more page if the block's last page has more than 512 B free (`SPILL_SLACK`) and the
    block is under 2 pages (`MAX_SMALL_PAGES`), else it starts the next block; an entry too big for a page alone gets a
    block of `ceil((entry + 16) / 4096)` pages and no other entries. Restarts every 16 entries. Every CRC (blocks,
    index, filter) is seeded with the table id and the block's first page, so a block read from the wrong place (another
    table, a stale one at the same LBAs, another block of this table) fails its check instead of answering for the wrong
    keys; the footer's CRC is unseeded (it names its table). The index is a block with one restart per entry (pure
    binary search): shortened separator (`last <= s < next`; LevelDB's rule, plus cutting `next` when `last` is its
    prefix), exactly the last key for the last block, and the handle (`page`, `pages`). Bloom: 512-bit blocks, block
    from the hash's high half by multiply-shift, `k` probes of 9 bits from the low half (RocksDB `FastLocalBloom`, its
    `k` per bits/key: 6 at 10), sized from `Options::expected_keys` once.
  - Design deviations from the plan: the footer stores no keys, only their location (smallest = first key of block 0,
    largest = the last separator): keys go up to the 8 MiB values, and the manifest (7.3) keeps both anyway. Empty
    tables are refused (`BuildError::Empty`; no flush or compaction needs to write one). Spilling into a second page was
    added in the review round (orchestrator's decision): whole entries per page wasted up to half of every page for
    values of 1–4 KiB. `decode` functions check the CRC, then call the `parse` ones, which check only the structure:
    those are the fuzz entry points for 7.2b.
  - API: `Builder::new(Options)` (allocates the filter; `try_reserve` everywhere, so `OutOfMemory` is an error),
    `add(sink, key, Lookup)`, `finish(&mut self, sink, min_lsn, max_lsn) -> Footer`; pages go to a `Sink` (whole pages,
    in order; `Vec<u8>` is one) as each block fills. Every `add` error but a sink failure changes nothing; `finish`'s
    `Empty`, `LsnRange` and an allocation failure before its first write change nothing (retry), any later error
    poisons; after success every call is `Finished`. Readers: `Footer::decode`, `Index::decode` (validates every entry
    once: count, order, handles tiling the data pages), `Filter::decode` (`may_contain`, `may_contain_hash`),
    `Block::decode` (O(restarts)) with `get` (binary search, then a scan of one interval comparing keys incrementally:
    no key buffer) and a cursor `BlockIter` (`seek`, `next`; its key buffer is reused), `Block::validate`. `Table` is
    the in-memory whole-table helper (`open`, `get`, `iter`/`seek` across blocks, `smallest`, `largest`).
  - Tests: 25 unit tests (the format pinned: `KeyHasher` known vectors, since the bloom filter is on disk, and the bytes
    of a small table by CRC, with its first entries spelled out; varints; separators, also a proptest; single-entry and
    refused empty table; empty key and value; tombstones; an exactly full page and one byte more; values of 4096 and
    4097 bytes and larger, large keys; out-of-order, duplicate and too large keys refused before every entry of a
    sequence that fills, spills and crosses a large block change no byte; `finish` errors then a retry; a two-page block
    with entries across byte 4096 at restart intervals 1/4/16; sink failures at every write; pages stream out as blocks
    fill; bloom without false negatives, the false-positive rate under 1.5 %, an overfilled filter; CRC seeded by table
    and page, swapped blocks refused; footer checks; cursor seeks at restart intervals 1–1000 and across separators); 2
    model proptests against `BTreeMap` (512 cases each: random options, shared prefixes, values around a page and to 14
    KiB, keys to 9 KB, up to 1500 small entries; gets, absent neighbours, iteration, seeks with steps, block validation,
    footer counts) and an SSE4.2-equals-software table; 6 corruption proptests (1024 cases): any single bit flip is
    `Checksum` for every key of the hit block and right answers for all others (footer, index or filter: the table does
    not open), forged mutations with resealed CRCs, random bytes, structured random blocks and footers never panic and
    never loop; hand-encoded valid blocks the builder would not write (any restarts, `shared` below the common prefix)
    answer every key, and on every block that validates `get` agrees with `seek`. A mutation of `Block::get`'s prefix
    tracking is caught by the model and the hand-encoded tests.
  - Measured (host, release, SSE4.2 CRC; `cargo test -p sstable --release --test bench -- --ignored --nocapture`), 1M
    entries of 16 B keys and 64 B values: build 1.2–1.4 GB/s of entries (58–66 ns per entry), 72 MB table for 80 MB of
    entries (17k blocks, index 109 pages, filter 306 pages); block decode 306 ns (the 4 KiB CRC is ~270 of it); get in a
    decoded block (58 entries) 69 ns; bloom probe 8–13 ns, measured false positives 0.97 % at 10 bits/key (1.01 % in the
    second table); index find 143 ns; whole-table get present 0.96 µs (cache misses on a cold 4 KiB block plus its CRC),
    absent 17 ns; iteration 5.6 GB/s. 64 B values never spill (the last entry's slack is below 512 B), so these numbers
    are the same before and after spilling.
  - Space (data pages / entry bytes, 20k entries, `space` bench), whole entries per page → spill to 2 pages (→ 4 pages,
    measured, not taken): 1 KiB values 1.31 → 1.13 (1.05); 2.1 KiB 1.89 → 1.26 (1.08); 4.1 KiB 1.94 (own 2-page blocks,
    unchanged); 64 B 0.88 (unchanged). Cost at 1 KiB values: block decode 307 → 613 ns (1230 at 4 pages), whole-table
    get 1.0 → 1.4 µs (2.3 µs at 4 pages). 2 pages taken: most of the gain, half the read cost of 4.
  - Follow-ups: 7.3 (flush, manifest): write blocks to NVMe as the `Sink` hands them over, keep smallest/largest and the
    footer in the manifest, check the footer's `table_id` against it; 7.4 (block cache): cache decoded blocks so a hit
    skips the CRC (`Block::parse`), and consider an in-memory index of fixed-width key prefixes if the 143 ns binary
    search matters; a 3-way interleaved CRC would cut the block decode (also noted in 6.1); 7.2b: fuzz targets over
    `Footer::parse`, `Block::parse` + `get`/cursor, `Index::parse`, `Filter::parse` and `Table::open`; 7.3: let the
    `Sink` lend page buffers (DMA pages) for the builder to fill in place, saving the copy; values just above a page
    (4.1 KiB) still take 2 pages each (1.94×): a value-split or a shared tail page if real data has many.

### 7.2b Fuzzing

- [ ] **7.2b Fuzzing**: `cargo xtask fuzz` with cargo-fuzz targets for the RESP, WAL and SSTable decoders, and a short
  fuzz run in `ci`. Tier low (tooling and test-only code); one new dependency, `libfuzzer-sys` 0.4, in `fuzz/` only.
  - Layout: `fuzz/` is package `sifrdb-fuzz` with its own `[workspace]` and a committed `fuzz/Cargo.lock` (the root
    workspace and its lockfile are untouched); path dependencies on our crates; the root's pinned nightly applies.
    `fuzz/src/lib.rs` holds the shared helpers: a byte reader, a compact page-image encoding (a page count, then per
    page a head placed at its start and a tail placed at its end, zeros between: small inputs reach a block's entries
    and its trailer), CRC fix-ups (a fuzzer can't forge CRC32C, so targets recompute the WAL sector, superblock and
    SSTable CRCs unless a mode bit says not to), and the SSTable entry splitter (no `arbitrary`).
  - Targets (13), each asserting more than "no panic": `resp_parse` (pipelined parse; bounds of every argument; the
    request alone parses the same, its prefixes are `Incomplete` with `min_len` no larger than it; re-encoded with
    `Encoder` as a multibulk array it parses back to the same arguments: the encoder round trip, as replies have no
    decoder); `wal_superblock` (re-encode, `wal_region`, `decide`); `wal_recover` (a region from the bytes with
    selectable fix-ups of magic, seq, chain and CRC; reads inside the region and at most `region + 3 * batch` sectors,
    LSNs in sequence, record accessors agree, end within one lap); `wal_log` (differential: `Writer` records, group
    commits and checkpoints from the input, a crash tearing the batch in flight per sector; recovery returns exactly the
    acknowledged records, or those plus the whole torn batch, all of it when it landed whole); `sstable_footer`,
    `sstable_block` (iteration bounded; on a validated block `get`/`seek` agree with iteration and a `BTreeMap`),
    `sstable_index` (count, order, tiling, `find`/`locate` against a linear scan), `sstable_filter` (accepts exactly
    the in-range parameters), `sstable_table` (whole table with every CRC fixed, the table cursor equals the
    concatenated block cursors when all blocks validate, `get` finds keys the filter and index lead to their block),
    `sstable_diff` (`Builder` table vs `BTreeMap`: gets, absent neighbours, iteration, seeks, smallest/largest, counts);
    `netcfg_parse` (canonical form round trip, whitespace), `nvme_identify`, `steer_classify` (flow hash symmetric
    under swapped endpoints, never routed to itself).
  - Seeds: `fuzz/corpus/<target>/` (16 KB in all, 5 KB at most per target), made from the real encoders by
    `cargo test --manifest-path fuzz/Cargo.toml -- --ignored write_seeds`; a non-ignored test checks they are current.
    Growth goes to `target/fuzz-corpus/<target>/` (the seeds dir is libFuzzer's second corpus, never written);
    artifacts to `fuzz/artifacts/<target>/` (ignored).
  - `cargo xtask fuzz [target...] [--time <secs>] [--jobs <n>] [--list] [<target> --replay <file>]`: one
    `cargo fuzz build --release --debug-assertions` (ASan) into `target/fuzz/`, then each binary runs directly with
    `-max_total_time`, all targets at once by default; a crash prints the target, the artifact and the replay command,
    exit 1; without cargo-fuzz, the `cargo install cargo-fuzz` hint. `ci` stage `fuzz`: every target 10 s, 6 at once,
    in the background next to loom and miri (its 6 CPUs are kept from the VM pool), `skip` without cargo-fuzz; about
    35 s warm.
  - Found: `sstable_block` found a real decoder bug within 20 s: `BlockIter` (and so `Block::validate`) never checked
    restarts past the last entry, so a restart offset *inside* the last entry passed validation and `get`'s binary
    search then decoded mid-entry (an error here; crafted bytes could answer a key iteration never shows). Fixed in
    `crates/sstable/src/block.rs` (`step` refuses an unpassed restart at the end; `seek_to_end` marks all passed), with
    the regression test `restart_inside_the_last_entry_is_refused`. The 7.2 proptests missed it (random restarts
    rarely land inside the last entry with everything else valid). Not changed: `superblock::decode` accepts nonzero
    bytes in 80..4096 when the CRC matches, though the format says they are zero (the target compares bytes 0..76).
  - 5-minute run per target (13 in parallel on the 24-CPU dev host, from the seeds plus earlier runs' corpora): no
    crash. Exec/s: netcfg_parse 157k, steer_classify 128k, nvme_identify 91k, sstable_index 54k, wal_superblock 46k,
    sstable_filter 42k, sstable_footer 31k, sstable_block 30k, wal_recover 25k, resp_parse 11k, sstable_table 6.7k,
    wal_log 6.1k, sstable_diff 0.9k (builds a table per input). Mutation checks (each from the seeds alone, within the
    10 s ci budget): `resp` consumed one byte short (`pos = end - 1`) caught by `resp_parse`; `wal` record length check
    removed caught by `wal_recover` (out-of-bounds slice) in 1.9k runs; `sstable` index handle `pages == 0` check
    removed caught by `sstable_index` (needed a mode that totals the data pages from the handles; without it the
    first try missed); `netcfg` prefix up to 32 caught by `netcfg_parse` (shift overflow).
  - The orchestrator added the fuzz crate's own fmt check, clippy `-D warnings` and tests (seeds current) to the
    start of ci's `fuzz` stage (`xtask/src/fuzz.rs`, `lint`): it is its own workspace, so the root stages miss it.
  - Follow-ups: a `wal_recover` mode that also fixes record CRCs would reach the
    record checks more often; coverage reports (`cargo fuzz coverage`) not wired; decide whether `superblock::decode`
    should refuse nonzero padding.

### 7.3a `crates/lsm`

- [ ] **7.3a `crates/lsm`: layout, manifest, flush and recovery logic** (host). Tests: recovery after a crash at each
  step, proptest against a model, fuzzed manifest decoder.
  - Author's decisions (2026-12-24): a true LSM (memory holds only recent writes; flushed data lives in SSTables and a
    GET that misses memory reads them; the dataset may exceed RAM); the memtable is `crates/kv`'s hash store, sorted
    when frozen (`crates/memtable` stays for ordered scans); 7.3 split into 7.3a (this host crate) and 7.3b (kernel);
    a new ADR, [0010](decisions/0010-lsm-data-model-and-range-layout.md), refining 0002. Tier medium.
  - Done: a new no_std crate `lsm` (`forbid(unsafe_code)`, `alloc`; depends on `wal`, `sstable`, `crc32c`; no
    external crates). Everything that writes is a step machine handing out `Io::Write { lba, bytes }` / `Io::Flush`;
    reads hand out `GetStep::Read { lba, blocks }` and are fed the bytes; recovery reads synchronously (boot).
    `edit.rs`: the manifest edits and their pure decoder, the state they build; `manifest.rs`: the two halves;
    `extents.rs`: best-fit extents, coalesced, fragmentation counters; `flush.rs`; `table.rs`: open tables, the
    `Version` a read holds, `Get`; `recover.rs`; `sort.rs`: `StepSort`; `engine.rs`.
  - Layout (ADR 0010; `wal::superblock::layout`, superblock version 2 with the manifest and table regions at bytes
    80..112, version 1 refused, nonzero padding now refused too, which closes 7.2b's open question): header 1 MiB,
    manifest `clamp(R/1024, 1, 64)` MiB, log `clamp(R/4, 4 MiB, 2 GiB)`, tables the rest; at 256 MiB: 1 + 1 + 64 +
    190 MiB. The kernel follows it unchanged except for its log now being 64 MiB (it reads `wal_start`/`wal_blocks`);
    xtask's `LOG_SECTORS` follows (`ROTATE_AT` is now 8 MiB of log).
  - Manifest: two halves, each a log in the WAL's sector format written by `wal::Writer` and read by `wal::recover`
    (torn batches dropped whole, later-batch damage refused: no new torn-write code), records = edits (generation, add
    table, remove table, checkpoint, next table id); a commit is one batch; a commit that does not fit is applied to
    the state and written as a snapshot of a new generation (above any a half's first page claimed at recovery, so a
    retried snapshot never shares a log id with a torn one's leftovers) into the other half. Half log ids derive from
    the superblock's log id and the generation, which recovery reads from the first record before checking it with the
    id it gives (a claim above `MAX_GENERATION` = 2^62 - 1 is no half; a snapshot that would pass it is `Full`).
    Recovery keeps the valid half of the highest generation; a damaged half claiming the valid one's generation or a
    newer one refuses the boot, as does an empty one claiming the same (a torn snapshot reads as empty, its log id is
    new, and claims a higher generation; a stale half is older). Damage to a half's first page can hide its claim, so
    the chosen half is checked against the log (`wal::sector_seq`): a later lap's sector in its checkpoint's slot, or
    in the slot where replay ends, means a newer half was lost and recovery refuses (`RecoverError::Stale`) instead
    of silently rolling back. A commit's edits are checked by applying them to the state and reverting them (no copy
    of the state; overlap checks are one range query on an index of extents by first page), and applied once
    durable.
  - Flush: `begin_flush(FlushPlan)` allocates an extent of an upper bound (3x the entry bytes plus index, filter and
    footer; the largest free run if it holds the lower bound), `add` per sorted entry (refused with `Pending` while
    pages are staged: one block at a time), `finish` gives the extent's tail back, takes the largest key from the
    staged index and opens the table from its staged index and filter, then: table writes, Flush, the commit (next table id, add table, checkpoint), Flush, `FlushDone`
    with the checkpoint the log may `release` to. An empty memtable commits only the checkpoint. `abandon` before the
    commit is staged frees the extent; after, the engine is poisoned (the commit may be on disk) until a restart.
    A `Flush` dropped without its end or `abandon` trips a debug assertion.
  - Log reuse in `crates/wal`: `AppendError::LogFull` split into `NeedsFlush` (no room before the checkpoint:
    back-pressure) and `LogFull` (LSNs used up); `SealError::LogFull` is now `NeedsFlush`; `used_sectors`,
    `free_sectors`, `oldest_seq`. The kernel maps both append errors to its `-ERR WAL full` until 7.3b (2 lines).
    A checkpoint is a log `Position` plus the last LSN the tables hold: replay starts at the position and skips
    records up to that LSN.
  - Recovery in two calls: `recover` (manifest, tables, extents: the `Engine` and the checkpoint) and `replay` (the
    log from the checkpoint; each record goes to a callback with a `Resolver` whose `get` reads the tables, so a
    record relative to a base that lives only in a table can resolve it; the callback's first error stops replay).
  - Reads: per table (L0 newest first) the manifest's key bounds, the bloom filter (kept in memory), the index (copied
    into a flat in-memory array at open: binary search with no decoding), then one block. `Engine::table_memory`
    counts indexes and filters. A removed table's extent is reused only once the removal is durable and no `Get`
    holds a `Version` with it (`reclaim`).
  - Design deviations: the layout lives in `wal::superblock` (which `lsm` depends on), not in `lsm`; manifest key
    bounds are cut to 256 bytes (`Bound`: a cut lower bound stays below every key, a cut upper bound covers keys that
    start with it), so an edit is at most 580 bytes and a 64 MiB manifest holds ~55k tables; the checkpoint carries an
    LSN as well as a position.
  - Simulated disk (`crates/lsm/tests/common`): 512-byte blocks with a volatile write cache; a power cut at any write
    or flush (the failing write may land); crash modes lose all, keep all, a random subset of writes, all but a torn
    last write, or a random subset of every write's sectors. This covers 6.3's "power-loss simulation" follow-up on
    the host (the kernel's E2E still kills QEMU, which keeps handed-over writes).
  - Tests (host): unit tests (edit encodings, every prefix and an extra byte refused, every field check, state rules,
    snapshots rebuild the state; extents best fit, coalescing, double frees; the step sort at every size and budget,
    stable, comparisons per step bounded); superblock layouts at 10 MiB to 64 TiB and both block sizes, parts tiling
    the range; the log wrapping 50+ laps through lagging checkpoints with exact accounting; crash sweeps (a cut at
    every write and flush, recovered under all 5 modes, then writes, a flush and a clean restart on top) of a flush
    (10 cut points), an empty flush, a manifest compaction into a blank half and over each older generation, a
    multi-page snapshot with cut bounds, a torn multi-page snapshot followed by the next one (24 seeds: its generation
    is above the torn one's claim), a log wrap through back-pressure flushes (15), a removal; recovery refuses a
    lost newest half once the log ran past the older checkpoint (damage to its payload or to its claim) and keeps the
    older half before that; refuses a half claiming the valid generation (damaged or empty); claims of `u64::MAX`
    (ignored) and `MAX_GENERATION` (the next snapshot refused `Full`, nothing changed); replayed appends whose base is
    only in a table (a value, a tombstone); a checkpoint inside a group-commit batch (3 records skipped, 2 replayed);
    a proptest that a finished table fits `page_bounds`'s upper bound (256 cases: values of 2049-2100 B and 4097 B,
    1-byte keys, 6000 tiny entries and tombstones, 300 B keys); a proptest against a `BTreeMap` (96 cases of up to 300
    ops: puts to 9 KB, deletes, appends, group-commit batches of 2-8 records that must land all or nothing, keys over
    256 B sharing their first 256 bytes, gets, flushes, power cuts, restarts, step-sorted flushes) and a fixed 3000-op
    run (172 flushes, 161 recoveries, up to 159 overlapping tables); the extents checked
    against the tables after every op (no overlap, no leak); decoder proptests (round trip, any byte changed, inserted
    or removed decodes canonically or not at all, random bytes); every bit flip and random page damage in a manifest
    region recovers to a committed state or is refused (826 refused, 337 an older commit, 1097 unchanged); recovery
    refuses a damaged footer, index or filter page and another table's footer; flush errors change nothing; abandon
    paths; `NoSpace`; reads' filter counters; a 256 MiB superblock layout end to end. Fuzz target `lsm_manifest`
    (one record canonical; a half of fuzzed records with valid CRCs recovered, state consistent), 30 s: 238k runs,
    no crash. 9 mutation checks caught (lowest generation wins; tables read oldest first; extent tail not given back; a
    retried snapshot reusing the torn one's generation; no log check of the chosen half; `<` for `<=` in the
    generation refusal; claims above `MAX_GENERATION` accepted; the resolver finding nothing; `page_bounds` with 1x
    the entry bytes instead of 3x; 2x is not caught: no shape tried fills a block less than half).
  - Measured (host, release, SSE4.2; `cargo test -p lsm --release --test bench -- --ignored --nocapture`): flush of
    16 B keys and 64 B values ~1.05 GB/s of entries (76 ns per entry, 100k and 1M), 1 KiB values 5.9 GB/s; step sort
    79 ns per key at 100k, 169 ns at 1M (std `sort_by` 29 / 57), budget 256 per step: p99 2.6 / 5.5 us; `Get` of a key
    in the oldest of N overlapping tables, pages in memory (a 4 KiB copy per read included): 490 ns at 1 table, 597 at
    4, 846 at 16 (~25 ns per extra table: one filter probe). Recovery of a full 64 MiB manifest (8192 one-page
    commits, 8192 tables opened, pages in memory): 75 ms, 9.2 us per table; a one-entry flush with its commit costs
    14.6 us at 100 tables and 25.6 us at 8192 (the copy of the `Version`'s list, now an insert at its place instead
    of a re-sort, which cost 114 us there).
  - Flake seen during this task's `ci` (not caused by it: no driver change): `nvme_one_core_interleaved_reads_and_
    writes_see_completed_writes` once read a block of 512 B that matched no round (`None`) under heavy overlap (783 reads
    saw a write in flight, against 96–318 in calm runs); 0 failures in 34 reruns (24 of them 4 VMs at once). Either
    QEMU's host I/O tears a read that overlaps a write (page cache copy; NVMe promises one-LBA atomicity) or a page
    reached the wrong command. The failure message now prints the head round, LBA and how many words match it, so
    the next occurrence tells them apart; follow-up for the next NVMe task.
  - Follow-ups for 7.3b: tombstones, an LSN range and freeze in `crates/kv`; seal the log's active batch at a freeze
    so the checkpoint is the batch boundary after the frozen LSN; the memtable cap at most a third of the log and a
    flush started well before `free_sectors` runs out, with `NeedsFlush` parking writes (not `-ERR WAL full`);
    relative redo records (APPEND, INCRBY) replayed after a checkpoint must resolve their base through `replay`'s
    `Resolver` (memtable first) or be logged as absolute results; the plan (not decided yet): INCR/INCRBY log the
    resulting integer, APPEND resolves its base at replay; the frozen memtable answers reads until `FlushDone`;
    asynchronous `Get` on the NVMe queue; boot recovery through `lsm::recover` and `lsm::replay`, a `Stale`
    refusal reported clearly; a finished-format check that the
    manifest is blank; one block staged at a time in a flush (pipelining, and DMA pages lent to the builder from
    7.2's follow-up); the manifest's batch buffer keeps the last commit's size (a snapshot can be MiBs).
  - Follow-ups for 7.4: compaction as a combined add/remove commit with `CommitError::Full` (the snapshot no longer
    fits a half) as its trigger of last resort; level order in `Version`; cut bounds make overlap checks conservative;
    damage to the newest commit of a manifest half reads as a torn write (as the log's last batch): a durable end
    pointer would tell them apart; a table that outgrows its extent fails with `NoSpace` (no automatic retry).

### 7.3b-i Store as memtable

- [ ] **7.3b-i Store as memtable** (host, `crates/kv`). Tests: unit, proptest of ordering and of the merge against a
  model.
  - Author's decisions (2026-12-24): DBSIZE and KEYS exact, by a merge scan over memtables and tables (asynchronous
    in the kernel); SET and MSET stay blind writes; 7.3b split into 7.3b-i (host logic) and 7.3b-ii (kernel). Tier
    medium.
  - Done: `crates/kv` now depends on `lsm` (no external crate added). Command execution moved from the kernel into
    `kv::exec` (`Op`, `Args`, `execute` returning `Exec::{Done(Outcome), Read(i), Scan}`); the kernel's `execute`
    calls it and maps outcomes to replies, behaviour unchanged (no tables in the kernel yet: `Read`/`Scan` cannot
    happen there and map to an internal error).
  - Memtables (`mem.rs`): the active `Store`, up to `MAX_FROZEN` = 4 frozen `Rc<Store>`s (read-only, oldest
    first: `to_flush`, dropped by `flushed`; reads look newest first; loans of their values outlive them: they hold
    the value, not the store), and whether tables may exist. Once anything lies below the active store, DEL writes a
    tombstone (charged like an entry with no value) instead of removing the entry; `len()` counts live entries. Each
    store keeps the LSN range of the records it holds (`Log::append` now returns the LSN). `freeze` refuses `Busy` at
    `MAX_FROZEN`; its `Rc::new` is the crate's one infallible allocation (`Rc::try_new` is unstable). Each store has
    the active store's cap (memory holds at most 5 caps of entries). `flush_order` collects a frozen store's entries
    and sorts them with `lsm::StepSort` in bounded steps, then gives the `FlushPlan` and the sorted `(key, Lookup)`
    input of `lsm::Flush`. `Entry` stays 32 bytes (hash, boxed key, value; a const assertion).
  - Old values: every store write has an `_over` form taking the key's state below the active store
    (`Older::{Absent, Frozen, Table}`) as a plain value; `None` with a miss is `WriteError::NeedsRead` and changes
    nothing (GETSET checks for the miss before copying the value). `exec` passes `Absent` up front when nothing lies
    below (no second lookup), otherwise looks in the frozen stores, then the caller's table result (`Known`), and
    returns `Exec::Read(i)` when that is not known yet. Multi-key DEL/EXISTS ask per key (a key named twice is read
    once) and apply all at once (one record). A closure argument to the store's writes made every hit slower
    (monomorphized hit path: SET 270 ns against 165); a plain value fixed it. GET is answered before the general
    dispatch, with one lookup.
  - FLUSHALL is logged, then applied: `flush_all` cannot fail (it clears the active store and drops the frozen list;
    scans and flushes hold their own clones), so a logged FLUSHALL is never left unapplied; its LSN goes into the
    emptied active store's range.
  - Redo: INCR/INCRBY already log their result as a SET (absolute); APPEND stays relative and `Memtables::replay`
    resolves a base missing from the memtables through a `TableRead` (`lsm::Resolver` implements it); DEL with older
    data replays as a tombstone, FLUSHALL drops the tables (`take_tables_dropped`). Replay may hold
    `set_replay_stores(n)` caps of records (default 1: a log larger than one store still refuses the boot, as the
    kernel test `wal_replay_over_the_memory_cap_refuses_instead_of_dropping` requires); 7.3b-ii sets
    `1 + MAX_FROZEN`, since the log after a checkpoint may hold every frozen store's records too, and then freezes
    and flushes the over-cap active store. Chosen over freezing during replay: replay runs before the flush machinery
    and a freeze there would need flushes at boot.
  - Sequencer (`seq.rs`): a bounded, preallocated slot array (`Sequencer::new(capacity)`); `admit` gives `Run` or
    `Wait(ticket)` (`Full` is back-pressure: stop reading the connection), `hold` registers a `Run` command that
    needs a read (`Full`: it must not run yet), `finish` frees the slot, `next_ready` the earliest waiting command no
    earlier unfinished command on one of its keys blocks. Up to 4 key hashes inline; more keys, DBSIZE and FLUSHALL
    wait for everything before them and block everything after (barrier). Guarantee: commands on a key run in
    arrival order; others are not held up. The kernel's part (documented): submit in arrival order, reply in each
    connection's order, run a command's store step only when it is `Run`/ready.
  - Merge scan (`scan.rs`): `begin_scan(version, pattern)` freezes the active store if it has entries, then holds
    every frozen store (`Rc`, immutable) and the caller's `lsm::Version` until the scan is dropped; it counts and
    matches the stores synchronously (newest first, tombstones and shadowed copies skipped), then steps through the
    tables like `lsm::Get` (`ScanStep::Read { lba, blocks }` fed with `feed`, `Yield` at the step budget), newest
    table winning ties, a table key skipped when a held store has an entry for it. The scan sees the keyspace as it
    was at `begin_scan`, whatever is written, frozen, flushed or cleared meanwhile, and overlapping scans are
    independent. Chosen over epochs: the first design stamped every entry with a scan epoch (`Entry` 32 -> 40 bytes,
    on every key) and pinned stores in `Memtables` while any scan was open; it undercounted when a scan began after
    a store another scan pinned had been flushed (the store skipped in memory, its table keys skipped as "in memory
    at the start"), and pins never drained while scans kept overlapping. The price of freezing: a scan over a
    non-empty active store adds a frozen store (a small table to flush; more L0 tables until 7.4), and a scan is
    refused `ScanError::Busy` while `MAX_FROZEN` stores wait for their flush (an empty active store needs no freeze).
    `lsm::Version` gained `blocks`, `block_read` and `for_each_entry` (a block decoded with its CRC check). KEYS
    uses `glob.rs`, a port of Redis's `stringmatchlen` (iterative with star backtracking, the same nesting limit of
    1000 star groups, `[a-]`, `\` escapes, the empty-subject quirk; KEYS `*` skips matching).
  - Tests (host): `tests/memtable.rs` (15: the memory-only path equals the old one; misses ask and change nothing
    until answered, for every one-key command over a value, a tombstone and an absent key in a table; multi-key
    commands, a repeated table key read once; tombstones charged and shadowing; a frozen store's reads and loans;
    frozen stores stacked newest first, `Busy` at `MAX_FROZEN`; GETSET, INCR, SET NX/XX, APPEND, GET, EXISTS, DEL
    over a tombstone in a frozen store; LSN ranges; FLUSHALL refused by the log changes nothing, applied puts its LSN
    in the range; replay within and beyond its caps; the flush order sorted in steps of every budget and flushed
    through `lsm`; a flushed store read from its table; FLUSHALL over tables; replayed APPEND with its base only in a
    table through real `lsm::recover`/`replay`; replay without tables equals the plain store); `tests/seq.rs` (unit
    tests incl. `hold` after `Run` queueing a later command and `hold` refused `Full`, a 512-case proptest against a
    sequential model with reads completing in random order, back-pressure and barriers, and a fixed run that must see
    commands overtake others); `tests/scan.rs` (a 96-case proptest of DBSIZE/KEYS over overlapping tables, a frozen
    and an active store at every budget; writes, freezes, flushes and FLUSHALL between steps do not change a scan's
    answer; two overlapping scans with a flush between their begins (the second's `Version` holds the table of the
    store the first holds) and with a FLUSHALL between them (its LSN in the active store's range), both exact;
    `Busy` and the empty-active case; many blocks and tables; a damaged block fails the scan; Redis glob cases and a
    20k-case proptest against a recursive port of `stringmatchlen`). Under miri the table tests and proptests are
    left out. Mutation checks, all caught: `next_ready` ignoring waiting commands; `conflicts` ignoring waiting
    commands; ties won by the oldest table; table keys checked against the newest held store only; the memtable pass
    counting shadowed copies (the epoch-era checks, `born <= epoch` and `flushed` not pinning, are gone with it).
  - Measured (host, release; `cargo test -p kv --release --test bench -- --ignored --nocapture`, 100k keys, 16 B
    keys, 64 B values, random order; the store's methods inlined into the loop against `exec::execute` behind
    `#[inline(never)]`, the same store): GET 38-53 / 34-50 ns, SET 278-304 / 273-295, GETSET 279-315 / 291-315,
    logged SET 301-338 / 311-352, without and with older data (writes that hit); ±10 % between runs. A copy of the
    kernel's old `run` (a match over the store's methods behind `#[inline(never)]`) measured 160-250 ns per GET hit
    after `Entry` shrank, against 21 ns for the same lookup inlined (tight code in the disassembly; not explained),
    so it is no longer the baseline.
  - Follow-ups for 7.3b-ii: map `Exec::Read` to an asynchronous `lsm::Get` and rerun the command with `Known`, and
    `Exec::Scan` to a scan task (DBSIZE; retry on `Busy` after a flush), wire KEYS (not a command yet); the sequencer
    per core with the kernel's obligations above; flush frozen stores oldest first, call `flushed` once the table is
    in the current `Version` (a scan's `Version` must hold every flushed store's table); `set_replay_stores(1 +
    MAX_FROZEN)` and a freeze after an over-cap replay; FLUSHALL with tables must remove them in the manifest before
    the next flush and at replay (`take_tables_dropped`), and a frozen store being flushed during FLUSHALL must not
    be committed; a memory budget across the active and frozen stores (each has the full cap today); the scan's
    memtable pass is O(memtable) synchronous and reads one block at a time (pipeline reads); `flush_order` copies the
    entry pointers (O(n) before the steps start); `next_ready` is O(capacity^2) (fine at small capacities); MGET is
    not supported; the slow pre-existing miri test `replayed_append_to_a_lent_value_near_the_cap_charges_the_same`
    (~60 s of kv's miri run).
  - End to end (orchestrator): `cargo xtask bench --repeat 3` over user networking (the tap baseline's `sifr0` was
    down), HEAD vs this change on the same setup: 17 of 18 cases within ±4 % rps, p99 equal or lower everywhere (PING
    c8 −10.6 %, not a store path: noise). User networking caps the sensitivity; a tap run comes with 7.3b-ii.
  - Orchestrator's decision on the replay cap: `set_replay_stores(n)` (default 1 cap, today's refusal); 7.3b-ii sets
    `1 + MAX_FROZEN` so the unflushed frozen stores of a crash replay without refusing the boot.

### 7.3b-ii LSM in the kernel

- [ ] **7.3b-ii LSM in the kernel** (draft by the implementer; numbers from this change's runs on KVM under WSL2).
  - Decisions (orchestrator): replay holds `1 + MAX_FROZEN` caps; `--wal off` stays memory-only (no tables, the cap
    answers `-OOM`; `bench` runs that way); test knob fw_cfg `opt/sifrdb/memtable` (MiB, 1-1024) with xtask
    `--memtable <MiB>` for `run`, `qemu-test` and `e2e`.
  - Module `kernel/src/kv/lsm.rs` (docs at its top). Boot: format writes the superblock and an in-memory
    `lsm::Engine` (the manifest stays blank until the first flush); recovery is `lsm::recover` (blocking reads in
    `block_on`, 256 KiB at a time), `lsm::replay` into new memtables (APPEND bases through `lsm::Resolver`), a
    replayed FLUSHALL removes the tables before serving, and an over-cap replay is frozen and flushed after
    `install` spawns the flusher and `READERS` = 8 reader tasks. Refusals (`Stale`, corrupt, I/O) are logged per core
    and keep the service down. Finishing an interrupted format also requires both manifest halves' first pages blank
    on the blank cores, and a formatted core with a manifest commit (generation > 0) or tables is `NotEmpty` (a page
    of an earlier format claims a generation but does not decode with the new log id: ignored).
  - Freezing (`admit`, before every write in the same synchronous step): at the freeze size (16 MiB default, or the
    fw_cfg size, at most a third of the log), before the hard cap (`MEMORY_CAP`), when the active store's records
    take `log_share` of the log (a third, or twice the freeze size if less: an overwrite-heavy store that does not
    grow still flushes, so the log is reused and replay stays short), or when the log has no room. Memory budget:
    `BUDGET` = 2 x `MEMORY_CAP` over the active and frozen stores. Back-pressure: no room in the log, over budget, or
    a full store that cannot freeze (`MAX_FROZEN` waiting, or a FLUSHALL's table removal not durable yet) park the
    write through the log's `Busy` path (the new `LogRefusal::NeedsFlush` maps the writer's `NeedsFlush` there);
    only no room in the table area (`-ERR disk full: no room to flush, write refused`) or a broken table write
    (`-ERR table read failed`) refuse. `-ERR WAL full` remains only for a log the flushes cannot free. A full check
    takes about six borrows (store, log, this state), so it leaves a window: the store bytes and log sectors (a
    record's sectors plus one of padding) later writes may add before any limit can be reached; a write inside it
    pays one borrow. A freeze, a FLUSHALL or a test hook closes the window.
  - Deviation: no seal at freeze. The checkpoint is the start of the pending batch (the sectors after the batch in
    flight, or after the durable position) and the last appended LSN; records of the frozen store in that batch are skipped at replay by LSN.
    The flusher waits until that LSN is durable, so `release_to(checkpoint)` is always behind the durable position.
  - Flush (one task per core, oldest frozen first): sort in steps of 4096 (`FlushOrder`), `lsm::Flush` adds in
    steps of 512 entries; staged table pages are copied into up to 64 contiguous DMA pages (`Batch`) and written as
    one command (the first version wrote each 4 KiB block on its own: 10 MB/s per core; batched: ~105 MB/s per core
    with all 4 flushing at once), then the device flush, the manifest commit, `Memtables::flushed` once the table is
    in the current `Version`, the log released to the checkpoint. The line `kv: CPU <c>: flushed <n> entries (<k>
    KiB) into table <id> (<p> pages) in <t> us` follows each commit, after `flush of table <id> begins` (after
    `begin_flush`) and `flush of table <id> commits` (the table built; the last pages, the device flush and the
    manifest write follow): the crash loop anchors kills on these lines and counts the kills that land inside a
    flush. A failed log stops the flusher (`may_flush`), which then sleeps. Pages of a removed table go back
    (`reclaim`) when the last read or scan holding its `Version` ends, not only after the removal. FLUSHALL:
    the frozen stores go, the flusher commits the tables' removal before any further flush, a flush of a dropped
    store is abandoned before its commit, and no freeze happens until the removal is durable (no read can see a
    dropped table).
  - Reads that miss memory: `Exec::Read` becomes a job (`MAX_JOBS` = 64 per core, preallocated; the sequencer has
    the same capacity); its arguments stay lent (a remote request's lent memory, or a local request placed in the
    connection's arena like a forwarded one). Readers run `lsm::Get` over the core's NVMe queue (one cached DMA page
    for one-page blocks) and rerun the command with `Known`; multi-key commands read their missing local keys one
    after another (not batched yet). The sequencer holds later commands on the key; replies keep connection order
    and wait for durability like any reply (remote ones held until durable). `Exec::Scan` (DBSIZE with tables, and
    the new KEYS: `Op::Keys`, `Cmd::Keys`, routed to all cores, glob from 7.3b-i) runs as a scan job (`SCANS` = 4),
    retried after a flush on `Busy`; KEYS parts are RESP-encoded per core and lent to the connection's core, which
    writes the array header and the parts. `Sequencer::cancel` withdraws a registered command that could not be
    placed. A remote job keeps its slot until its answer is out, so `held` (allocated for `MAX_JOBS`) never grows.
  - Retries and what wakes them (review blocker): a command refused for want of a job (a remote one waits as a log
    stalled request), a scan refused for want of a slot (`retry_q`) and a remote answer that met a full ring
    (`held`) used to run again only after a log batch or a flush, so a core serving only reads could hang. A retrier
    task per core now runs `held`, the log's stalled requests and `retry_q` whenever a job or a scan slot comes free
    or an answer met a full ring (`want_retry`; each queue's doc names its wakers). A fan-out's local part parked
    for room (`submit_retry`) now holds its keys in the sequencer, so a later command on them from another
    connection queues behind it instead of overtaking it when room frees (its own connection parses nothing until a
    fan-out is answered, so it cannot overtake there).
  - Tests: QEMU `kernel/src/kv/tests/lsm.rs` (20, in WAL sessions with a 32 KiB freeze size; the test-engineer's
    hardening and the fix round included): writes of several
    memtables per core flush into tables and read back (overwrites, deletes) before and after restarts, also from
    tables only; every command on table-only keys, local and remote (DEL counts, EXISTS, INCR, APPEND, GETSET, SET
    NX/XX, STRLEN, DECRBY's error, multi-key EXISTS/DEL across cores), surviving restarts; DBSIZE and KEYS exact over
    tables with shadowed, deleted and new keys (patterns), after a restart too; back-pressure with the flusher held:
    `MAX_FROZEN` stores, writes parked without a reply, reads answer (a remote read queues behind the parked writes
    of the same source core: requests forwarded from one core run in order), all writes run once released; a full
    table area (test hook) answers `-ERR disk full`, acknowledged keys and reads stay, writes resume with room;
    FLUSHALL with tables (removed in the manifest, generation up, a frozen store held across FLUSHALL never
    committed, gone after a restart); flush throughput and recovery time (logged). Fix round: more remote misses than
    jobs and more DBSIZE scans than slots on one core with its readers held and no write anywhere, all answered once
    the readers go on; a remote answer to a full ring kept with its job and sent again; a parked multi-key DEL not
    overtaken by a SET of its key from another connection (the SET queues behind it; mutation-checked); FLUSHALL
    while a flush waits before its commit I/O; read latency at queue depth 1 (logged). Test hooks `READ_HOLD`,
    `COMMIT_HOLD`. Mutation checks: no wakeup from `want_retry` fails the jobs and ring tests; no sequencer hold in
    `submit_retry` fails the ordering test. The WAL tests adapted: the
    interrupted-format test blanks the manifest pages too, the replay-over-cap test uses a 600-byte cap (5 caps now).
    Host: `Sequencer::cancel`, `Op::Keys` is a scan, not a write. xtask: `--memtable` parsing and fw_cfg, the
    recovery and flush lines parsed, `KEYS` and `COMMAND COUNT` 20 in the redis-cli transcript.
  - E2E: the restart check runs at a 1 MiB memtable and adds 6144 keys of 1 KiB (some overwritten, some deleted);
    every core must recover tables (seen: 6654 keys, 10 tables, reboot to marker 3.3-3.8 s). The crash loop runs at
    a 1 MiB memtable with up to 8 big values per writer and iteration (was 1): every iteration flushes (seen: 30-50
    flushes in 3 iterations, 243 in 20); half the write kills wait for the next flush line and kill within that
    flush's duration after it (lands in the next flush or its commit); disks rotate at two laps of a log (was an
    eighth) and runs of `LONG_RUN` must show a log wrap and a flush-anchored kill. 3 iterations: 20-27 s (was ~20 s);
    20 iterations: 114 s, busiest log at sector 27036 (1.65 laps), every key verified. Fix round: anchored kills wait
    for the next `begins` line (was: the next `flushed` line) and each write kill is classed from the killed boot's
    lines (inside a flush, in its commit); long runs must show a kill inside a flush. 6 iterations: 31 s, 5 anchored,
    3 inside a flush (2 in the commit), every key verified after each.
  - Numbers (release, `qemu-test --release --filter lsm_`, KVM): flush 8 MiB of 1 KiB values per core at a 4 MiB
    freeze size, all 4 cores at once: 74-85 ms (100-114 MB/s per core), slowest flush 38-41 ms for 2.8 MiB / 785
    pages. Read miss (one 4 KiB block, 8 readers per core, 32 GETs pipelined): mean 0.62-0.76 ms, max 1.3-2.2 ms
    (QEMU's NVMe on a WSL2 file; the core polls while I/O is in flight). Recovery of 3 tables and a 2 MiB log tail
    (2048 records) per core: 186-281 ms per core (sequential 256 KiB reads to the torn tail). e2e release: server pass
    max 13.8 ms once (not investigated). Fix round: at queue depth 1 (one GET at a time, keys only in tables of the
    boot CPU) a table read takes 136 us on average (max 218 us), 1.00 block per read, against ~0.29 ms for one device
    read measured elsewhere; the 0.6-0.7 ms above is per read at a queue depth of up to 8 per core with all 4 cores
    reading. `blocks_read` counts only reads that succeeded. Flush rate in this run: 73-87 MB/s per core.
  - Follow-ups (7.4 and later): compaction (tables pile up: 243 L0 tables after 20 crash-loop iterations; a miss
    checks every table's filter); batch a multi-key command's reads and pipeline a scan's block reads; recovery reads
    synchronously at boot (overlap reads); a block cache; `heap_allocator::an_idle_core_collects_remote_frees` failed
    once in three full runs after the LSM tests ("the fill took only 512 frames"; the test-engineer reworked the test);
    KEYS over a large keyspace builds each core's whole reply in memory (Redis does too). CLAUDE.md documents
    `--memtable`.
  - Bench (orchestrator, `cargo xtask bench --net tap --repeat 3`, WAL off so the memory-only path): every case at or
    above the baseline (rps 0 to +42 %, p99 lower except SET c1 P16 +2.6 %); SifrDB/Redis 1.06× to 4.59× (SET c12 P16).
    The durable LSM path (WAL on, flushes, read misses) has no benchmark yet: follow-up for M9 (a `bench --wal on` mode).

### 7.4a Compaction and block cache logic

- [ ] **7.4a Compaction and block cache logic** (host, `crates/lsm`; draft by the implementer). Tests: proptest model
  check of the whole engine against `BTreeMap` with crashes, space amplification bounds, crash at every write of a
  compaction.
  - Done: three modules in `crates/lsm`, no new crate, no on-disk format change (the add-table edit has had a level
    since 7.3a; `lsm_manifest` seeds and the format version stay; a unit test checks levels 0-6 decode and 7 is
    refused). `levels.rs`: the policy; `compact.rs`: the picker and the merge step machine; `cache.rs`: the block
    cache. `Version` keeps levels (`table.rs`), `Get` searches them and the cache.
  - Levels (dynamic targets, RocksDB's `level_compaction_dynamic_level_bytes`): L0 holds flushes; levels 1-6 hold
    tables apart and sorted. The bottom level (6) targets the largest level's size (at least the base size), each
    level above a tenth of the one below, up to the first at or below the base size (the base level); levels above
    it target nothing (a table there must drain). L0 compacts into the base level, or the first level holding tables
    if higher (a newer key never sits below an older one). Sizes from the table area `A` in pages: target table
    `clamp(A/128, 16, 16384)` (1.5 MiB at the tests' 190 MiB, 64 MiB at 1 TiB), base level
    `clamp(A/16, 4T, max(4T, 65536))` (11.9 MiB, 256 MiB), ratio 10, L0 trigger 4, L0 stop 12 (a hint for the
    kernel), reads of 32 pages per input (`LevelConfig::for_area`, `Engine::set_level_config`).
  - Picking (scores in per mille): L0 its table count over the trigger, a level its pages over its target, the
    bottom never; the highest at or above 1000 (ties: the lower level), or with `force` the highest positive (for a
    flush refused `NoSpace` or `CommitError::Full`). L0: all its tables plus the output level's tables that overlap
    any of them; level n: one table, round-robin in the level's order (LevelDB's compact pointer, in memory only:
    the last table's bounds and id, so tables whose cut bounds tie are not skipped), plus the overlapping tables of
    n + 1. When that does not fit the free pages, `pick_fitting` takes the cheapest that does (below,
    "Progress"). Overlap and lookups use the cut bounds conservatively: `Version` sorts a level by
    (smallest bound, largest bound) with a cut bound after the uncut one of the same bytes, and a lookup takes every
    table from the last whose smallest bound is `<= key` back to the first whose largest bound is below it (proof
    sketch in `Version::level_candidates`); tables whose bounds cut to the same 256 bytes may lie in any order, so
    the merge puts a table whose bounds overlap the previous one's into a run of its own (found by the model test:
    a run's keys went backwards).
  - The merge (`Compaction`, like `Flush`/`Get`, no I/O): runs newest first (each L0 table, the level's table, the
    output level's tables in key order), each reads up to `read_pages` of whole blocks (`CompactStep::Read`, CRC
    checked, entries copied into the run's buffer); the smallest key wins, a tie goes to the newest run, older
    copies are dropped (`shadowed`), a tombstone is dropped when no level below the output level may hold its key
    (`Version::deeper_may_hold`). Outputs through `sstable::Builder`, one extent each, sized for the target table
    (or the one entry that starts it if larger; with the free space in smaller runs, the largest run, the filter
    sized to match: found by the fill test, an output wanted 39 contiguous pages with 38 the longest free run); an
    output ends at the target size, at the key count its filter is sized for (outputs of entries smaller than the
    inputs' average stay at the filter's false-positive rate), where it would overlap more than `ratio T` pages of
    the level below its own (LevelDB's grandparent limit: bounds the next compaction of one of its tables), or when
    its extent may not hold the next entry (a conservative page count of data, index, filter, footer), so a table
    never outgrows its extent. Then a device flush and one manifest commit:
    next table id, every output added, every input removed (a snapshot into the other half when it does not fit;
    `Commit(Full)` if even that does not). Once durable the outputs replace the inputs in the `Version`, the inputs
    go to `reclaim` (reused once no read holds them) and their cached blocks are dropped. A compaction runs
    alongside a flush (one of each): it yields while a flush's commit is staged; a flush's commit while the
    compaction's is staged gets `Commit(Busy)`, which changes nothing and is retried (`io_done` again). A removal
    of an input meanwhile (FLUSHALL) makes it `Stale` at its commit; `abandon` frees the outputs.
  - Headroom (`LevelConfig::headroom`, off by default until 7.4b runs compactions in the kernel: without them it
    only brought disk full at about half the area, and made `Outgrown` likelier near full): a flush is refused
    `NoSpace` when it would leave less free than the next L0 compaction's room (all of L0 with the new table, plus
    the output level, through `room_for`: input + 1/8 + 8 pages per output) or a deep compaction's
    (`(ratio + 2) T`), capped at half the area. Compactions check `room_for` their inputs at begin, after giving
    back the pages of removed tables no read holds (a review finding: counted before, they made a spurious
    `NoSpace`). Stated: with the live data (as one table) at 40 % of the area overwrites never meet "disk full"
    (tested, no compaction refused for room); disk full came at 78 % of new unique keys.
  - Progress (`levels` module docs state it): `begin_compaction` falls back to `pick_fitting`, the cheapest pick of
    each level that may compact, highest score first (L0's oldest table alone with what it overlaps below; a
    level's table with the fewest pages of its own and overlapping below), so compaction waits for room only when
    none fits. Bound: the cheapest table of level n with what it overlaps takes at most `T' (pages(n+1)/pages(n) +
    2)` (each table of n + 1 counted once per table of n it overlaps, so the overlaps add up to `pages(n+1)` plus a
    table per boundary); for the deepest level over its target the level below is at or under its own target, so
    `pages(n+1) <= ratio pages(n)` and the pick fits the reserve's `(ratio + 2) T`. L0's term holds while it is
    under half the area (the caller stalls flushes at `l0_stop`). Not covered: a level above the base level left
    holding tables after the data shrank (it drains into whatever it overlaps). Before this a pick that did not fit
    stopped compactions, and with the flushes refused for room the core was stuck (review finding).
  - Flush changes (7.3a follow-ups): a table that outgrows its extent is `FlushError::Outgrown`; `restart` frees the
    extent and starts over in one at least twice as large (and at least the plan's upper bound), and the caller
    adds every entry again (`NoSpace` if no run holds it). `Commit(Busy)` and `Commit(Full)` leave the flush in a
    wait phase (`io` gives `None`, `io_done` retries). A builder's `TableFull` (past 2^32 pages) is `TooLarge`.
  - Kernel (forced by the API, `kernel/src/kv/lsm.rs`): the table build moved into `build_table`; `Outgrown` moves
    the flush to a larger extent (`restart`, the gathered pages of the old extent dropped, every entry again from
    the sorted store; `LsmStats::flush_restarts`), a `restart` without room is the disk-full path like every
    `NoSpace` (FLUSHALL clears it), never `broke()`; `flush_io` returns `FlushFail`: `Commit(Busy)` yields and
    retries, `Commit(Full)` is disk full (abandoning frees the extent), anything else breaks as before. `Engine`
    grew (level config, compact pointers, cache: 832 bytes) and debug builds moved it through enough temporaries
    to put `wal::start_core` over the 16 KiB frame budget: the engine's format/recovery moved to its own
    `#[inline(never)] open_engine`.
  - Block cache (`BlockCache`, per core, single-threaded): blocks after their CRC check, keyed by (table id, block
    page), in one open-addressing table (linear probing, at most half full; a hit reads one entry, then the block,
    and re-parses the trailer with `Block::parse`). Budget in bytes: each block charges the caller's footprint of
    its bytes (the kernel passes `heap::footprint`) plus two table entries; a large entry's block (more than two
    pages) above an eighth of the budget is not cached. The table's slots past the two charged per block (its size
    rounds up to a power of two) are outside the budget: at most 96 bytes per 4 KiB of budget (about 2 %), counted
    by `fixed_memory`. Eviction: sampled LRU (an insert or hit stamps the entry;
    an insert that needs room evicts the oldest of the next 16 held entries from a rotating hand); CLOCK was tried
    first and evicted fresh inserts that hashed just ahead of the hand. No allocation on a hit (the table is
    allocated by `new`); an insert allocates the block's copy. The engine owns it (`set_cache`, disabled by default)
    and invalidates a table's blocks when a commit removes it (`Commit::io_done`, compaction's install). `Get`
    gained `step_cached` (borrows the cache immutably, so a value can borrow it) and `feed_cached` (inserts).
  - Tests (host): unit (cache: hits, misses, budget never passed, a footprint with rounding, eviction keeps
    recently read blocks, invalidation over long and wrapping probe runs against a model, invalidation sees every
    entry; level sizes per area; size estimates against `sstable`'s filter; levels decode); `tests/model.rs`: a
    second proptest (96 cases, up to 300 ops) of the whole engine with compaction after every flush, forced
    compactions, overwrite runs, full merge scans and power cuts inside flushes and compactions, in the area's
    config with a block cache or in tiny levels (ratio 2) so several levels hold tables; every get and scan matches
    the model, extents agree, levels apart (by actual keys), L0 within trigger + 1; the fixed 3000-op run with
    compaction (172 flushes, 161 recoveries, 39 compactions, at most 6 tables and 3 in L0; tiny levels: 236
    compactions into L3-L6, at most 17 tables, 1 in L0); the old run without compaction kept (159 L0 tables).
    Fix round (review): the model proptest also runs interleaved (a parameter): no compaction after each flush,
    `Step` ops advance a running compaction between writes, flushes (whose commits then wait for its staged one),
    FLUSHALL (a flush, then a removal of every table: a running compaction goes stale), forced compactions and
    reads left open across ops (`OpenGet`/`FinishGets`: each finds what the tables held when it began); flushes
    stall at `l0_stop`; tiny levels get a block cache; a compaction refused `NoSpace` fails the run; the extent
    check counts the extents of removed tables reads hold (`Engine::reclaiming`) and of the running compaction
    (`Compaction::extents`) and checks none is free. A fixed interleaved run: 150 open reads, 1 + 5 flush commits
    that waited, 1 + 2 stale compactions, L0 at most 10 of 12 (area, tiny). The tiny-levels long run sees tables of
    a level whose cut bounds tie (asserted). Unit test of `level_candidates` with tables whose bounds cut to the
    same 256 bytes (id order between them), keys between, after, before and in them: exactly the tables whose
    bounds may hold the key. `tests/compact.rs` also: a table overlapping 105 bottom tables at 40 % fill (built
    with a huge target): its compaction does not fit, 10 cheaper picks and 17 forced compactions keep writes
    going; outputs split at the grandparent limit (sparse keys over many bottom tables: 4 outputs, each within the
    limit plus two tables); a tombstone kept while only a deeper table's cut bound may hold its key, one past
    every bound dropped; a read holding its version across a compaction (old answer from the old tables, no held
    extent reused by five later flushes, all freed once it drops); a compaction that fits only with the pages a
    read just let go starts (mutation-checked: counting before `reclaim` fails it, as does dropping the
    grandparent split for its test).
    `tests/crash.rs`: crash at every write of an L0 compaction into the bottom (14 cut points: outputs' pages, the
    device flush, the commit), a level compaction (6), a compaction committed as a manifest snapshot (5), each under
    the 5 crash modes, then writes, a flush, a forced compaction, a restart and a merge scan. `tests/compact.rs`:
    space amplification (2000 keys, 60k overwrites and 10 % deletes in a 16 MiB area: worst 1.22x outside L0 over
    20 checks, bound 1.5x plus two target tables; L0 at most 3; 407 compactions), the 40 % fill and disk full
    beyond it (refused flush changes nothing, every key reads back, FLUSHALL frees the area), the picker (trigger,
    forced score, base level moving up, round-robin per level), a compaction alongside flushes (yield, `Busy`
    retried, a flush's table during the merge stays in L0), a removal making a compaction stale (all extents
    freed), a full manifest relieved by a forced compaction (the flush's commit retried), reads through the cache
    (a hit reads nothing, a compacted table's blocks gone). `tests/engine.rs`: a table outgrowing its extent
    restarts and reads back after a restart; the outgrown path ends in `NoSpace` when no run is larger. The test
    disk's flush now applies its cached writes instead of copying the whole image, and the test model applies
    acknowledged writes in place (the space tests went from 160 s to 6 s in debug).
  - Measured (host, release, SSE4.2; `cargo test -p lsm --release --test bench -- --ignored --nocapture`,
    `compaction_and_block_cache`): compaction of 4 L0 tables of 250k entries (16 B keys, 64 B values) into 34
    bottom tables, pages in memory: 111-130 ms, 616-721 MB/s of input entries. `Get` of a random key over the 34
    tables: cold 1.02-1.05 us (a 4 KiB copy and a decode with CRC per read), warm cache 1.06-1.17 us: in memory a hit
    is not faster, since it reads the block straight from DRAM in several scattered lines while the cold path copies
    it into a hot buffer; against a device read (136 us in 7.3b-ii) a hit saves the read. One block: cache hit and
    search 68-81 ns against decode with CRC and search 367-383 ns.
  - Follow-ups for 7.4b: a compaction task per core (`begin_compaction` after each flush, forced on `NoSpace` or
    `Commit(Full)`; `Read` over the NVMe queue in up to 128 KiB; yield on `Yield`), with `headroom: true`; once it
    runs, `Commit(Full)` in the flusher should force a compaction and retry instead of reporting disk full; stall
    flushes at `l0_stop`; the cache on the read path (`set_cache` with `heap::footprint`,
    `step_cached` inside the engine borrow, a budget counted against the core's memory); disk full: deletes cannot
    land once full (the memtable holding them cannot flush), FLUSHALL is the only way out: admit a mostly-delete
    flush into the headroom or keep deletes possible otherwise; flushes need one contiguous run of up to three times
    the memtable (fragmentation can refuse one with free space): split a large flush into several L0 tables. Cache
    speed (review): benchmark hits against NVMe reads (`bench --wal on`), prefetch the entry and the block while
    probing, and keep the restart array's offset in the entry so a hit skips `Block::parse`.
  - Left (later): trivial moves (a table with nothing below moved by a manifest edit, not rewritten); the compact pointer is not persisted (after a restart a level starts at its first
    table); `Version::replace` sorts the table list per compaction commit (`O(n log n)`); 7.2's in-memory index of
    fixed-width key prefixes and the 3-way CRC; 7.3a's durable end pointer (damage to a half's newest commit still
    reads as a torn write); prefetching a cached block on a hit.

### 7.4b-i Compaction and block cache in the kernel

- [ ] **7.4b-i Compaction and block cache in the kernel** (draft by the implementer; numbers from KVM under WSL2).
  No new crate.
  - Design. A compactor task per core (`kernel/src/kv/lsm.rs`, module docs "Compaction"), woken by flush commits,
    removals, reclaims and forced requests; it steps the merge in `COMPACT_STEP` budgets, reads inputs over the
    core's queue (128 KiB per read) and writes through the flusher's batched path. Errors sorted (`Stop::of`):
    `NoSpace` and OOM abandon and mark the core stuck until a change, `Commit(Full)` forces the next pick, only I/O
    and `Corrupt` break. Flushes stall at `l0_stop` or when a level below L0 reaches 2x its target (without it the
    overwrite run reached 1.55x live below L0). Split flushes (`crates/lsm/src/flush.rs`, `Phase::Cut`): a flush no
    free run holds is cut into several L0 tables committed in one edit. Block cache: fw_cfg `opt/sifrdb/cache`
    (MiB per core, default 64, xtask `--cache`); point reads hit inside the engine borrow, scans read through.
  - Disk full (module docs "Disk full"): a refused flush forces compactions; the core is full once free pages fall
    under `full_floor` (room for the stores that may wait and a flush, plus half a deep compaction's room, at most a
    fifth of the area) or no forced compaction fits; it ends at `max(headroom, floor) + flush` free. While full only
    DEL and FLUSHALL are accepted; a flush may take half the headroom. Cleanup (author's choice: a table at a time;
    `crates/lsm/src/compact.rs`, module docs "Cleanup"): the bottom level is rewritten range by range (by its
    tables' largest keys) against the tables above (`S`), one commit per range; *merge* mode (drops `S` at the end)
    when the free pages hold `S` plus the largest bottom table, else *shadow* mode (outputs keep only keys `S` does
    not hold; `S` stays). Worth it only when tombstones above, less those a shadow pass already ran against
    (`LsmCore::cleaned`), are 1/16 of the bottom entries. An abandoned cleanup resumes after its last done range
    over the same `S` (`begin_cleanup`'s `after`; always in the shadow mode, as done ranges lack `S`'s keys). While
    full a DEL freezes the active store (no store waiting) at its freeze size or once its deletes make a cleanup
    worth it; the compactor does the same when it finds nothing to run (fix-round blocker: a full state entered
    with no store waiting and the compactor parked left the deletes in memory forever).
  - Numbers. Disk full at 80-81 % of the area live (new unique keys), then 3/4 deleted: one shadow cleanup of 78-137
    steps, writes back without FLUSHALL. Kernel overwrite test (40 % live, 3x the area flushed, release): write
    amplification 4.0, worst 1.36x below L0 (bound 1.5x). E2E overwrite run (64 MiB per core, `cache=unsafe`):
    562 MiB of tables, ~1600 compactions, worst 1.26-1.27x, 53 s. Crash loop: 20 iterations with 7 kills inside a
    compaction (4 in its commit), 148 s. Memory: ~150 MiB per core (memtables, cache, heap).
  - Tests. QEMU: compactions and reads, a long overwrite run, a compaction alongside a flush, FLUSHALL during one,
    disk full then DEL (one cleanup over all the deletes; held full after it, a flush of 2 deletes runs no second
    pass) and FLUSHALL, full entered with no store waiting then DELs (fails without the blocker fix), cache hits,
    compaction faults, a split flush. Host: `crates/lsm/tests/cleanup.rs` (partition, modes, stale, reads between
    steps, the full-then-delete policy, a shadow cleanup out of room resumed without redoing ranges, a merge one
    retried in the shadow mode), model op `Cleanup { shadow }`, crash at every write of a split flush (123 cuts),
    a cleanup (18) and a shadow cleanup (16). 7.4a picker bug found by the model test (output tables between two
    inputs; `an_output_level_table_between_two_inputs_joins_the_compaction`).
  - Gate: the first `ci` failed in e2e: the overwrite run's writers reconnect each round, and a connect right after
    the last round's closes was reset by the guest (no listen backlog; slirp had accepted it on the host). They now
    use `redis::connect_served` (a PING proves a socket took it). The debug lib test binary took 100-102 s of its
    120 s timeout under `ci`'s parallel load (72 s alone): the debug overwrite test writes the area once (release
    and e2e still three times, where the level stall is needed).
  - Follow-ups: the restart check and crash loop could use `cache=unsafe` too; the debug lib binary's time (split
    the LSM tests into their own binary or raise the per-run timeout before it grows again); 7.4b-ii:
    `bench --wal on` and cache speed-ups (prefetch while probing, restart offset in the entry).

### 7.4b-ii Durable path benchmark

- [ ] **7.4b-ii Durable path benchmark** (draft by the implementer; KVM under WSL2, slirp). No new crate.
  - Design (`xtask/src/bench.rs` module docs "Durability", "Table reads"; `redis_guest.rs` module docs). `bench
    --wal on`: SifrDB on a fresh `PersistentImage` in QEMU's default cache mode (guest flushes reach the host as
    fdatasync), `latest-wal.json` against `bench/baseline-wal.json`; `compare` refuses a baseline of the other WAL
    mode. With `--redis-baseline` a boot-time unit in the guest (`sifrdb-redis-data.service`, in the cloud-init
    user-data, so the guest was prepared once more) formats a blank NVMe data disk (the Debian cloud kernel has the
    driver), mounts it on `/var/lib/redis` and turns on `appendonly yes`, `appendfsync always` through an included
    file; without the disk nothing changes. The bench checks `INFO persistence` and `CONFIG GET appendfsync`, records
    `redis.persistence` (`aof-always`/`none`), and ratios, kept sections and baseline sources need the matching
    durability. Two GET cases over 500k keys run last (wal on: in the tables after the fill's flushes and its
    `DBSIZE` freeze; wal off: in memory, as `MEMORY_CAP` allows no more). Fills use 12 connections and fill only the
    keys not there yet. Durable SETs get 1000-48000 requests, wal-on GETs half.
  - Numbers (wal on, saved as the baseline; SifrDB/Redis rps, p99 ms): SET c1 P1 266/250 (6.7/6.2), SET c12 P1
    684/1305 (28/10), SET c1 P16 1997/4356, SET c12 P16 4671/17410 (53/11): 0.27-1.07x. GET c1 P1 3631/3628, GET
    c12 P1 17982/18931, GET c1 P16 39936/54427, GET c12 P16 129590/228267 (0.57x). Table reads: GET c12 P16 500k
    keys 149831 (wal off, in memory: 184459), GET c1 P1 500k keys 3992, p99 0.48 ms (wal off 4437, 0.46 ms). 8
    flushes, 0 compactions. Run time: SifrDB 206 s (fills 78 s), Redis 111 s; wal off 153 s.
  - Follow-ups: durable writes are fsync-bound per core: a round of 16 SETs spread over 4 cores waits for 4 host
    fdatasyncs (Redis: one per event-loop pass), and a pipelined connection fills at ~2.3k SETs/s, 12 at ~6-7k (Redis
    ~200k): fewer flushes per round (one log flush shared by the cores, or a longer commit window) is the lever. GETs
    with the WAL on ran at 0.5-0.75x their wal-off rate in 3 of 4 runs (roadmap 7.5). No guest report
    of block cache hits and misses (an INFO section in M8 would give them). 7.4b-iii (prefetch while probing, skip
    `Block::parse` on a hit) dropped by the author: table reads ran at 0.81x in-memory GETs, the network dominates;
    revisit in M9. The wal-off `bench/baseline.json` is from
    `--net tap` and lacks the two table cases.

### 7.5a Durable path diagnosis

- [ ] **7.5a Durable path diagnosis** (draft by the implementer; KVM under WSL2, slirp). No new crate.
  - Measured. `wal::WalStats` splits a batch's time into its write commands and its device flush (totals; largest
    since the last report) and counts replies that waited for durability, local (`server::Slot::tag` to written) and
    remote (held or stalled on the owner), with their total wait. With the WAL on, the boot CPU's quiet-period report
    (`net/echo.rs`) prints its `wal: core N:` and `lsm: core N:` lines (`key=value`) and sends a one-way `KV_REPORT`
    to the other cores, which print theirs (the counters are owner-only). `bench --wal on` waits for a full set after
    each fill and case (`xtask/src/bench_guest.rs`; ~0.6 s, replacing `CASE_PAUSE`), stores the difference as the
    case's `guest` object in `latest-wal.json` (ignored by `compare`) and prints a table.
  - Writes (per core; one run): SET c1 P1 (307 rps): 1.0 record per batch, write 0.26 ms, flush 2.5 ms. SET c12 P1
    (798): 1.9 records per batch, write 0.5 ms, flush 8.3 ms (max 17). SET c12 P16 (6842): 19.2 records per batch,
    write 0.5 ms, flush 10.4 ms (max 21.5); replies waited 18.6 ms (remote) to 23.3 ms (local). The 4 cores' flushes
    serialize on the host: a flush takes about cores-flushing-at-once x 2.6 ms, and the VM as a whole completes ~357
    flushes/s at c12 P16 (one host fdatasync at a time), each making one core's batch durable. Writes take 5-10 % of a
    commit; a reply waits about 1.3-1.8 commits (the batch in flight, then its own).
  - GETs: 0 batches, 0 reply waits and, over 100k keys, 0 table reads (no tables existed when the fill's DBSIZE ran,
    so it did not freeze); the 500k-key cases read tables through the cache (1.2M reads, 8689 misses, first reads).
    Mean latency with the WAL on was within -10/+8 % of a same-day wal-off run (0.217 vs 0.212 ms at c1 P1), +17 % in
    the table case (0.90 vs 0.77 ms). The rps gap of short cases comes from halved wal-on GET counts with
    redis-benchmark's 250 ms ticks (up to ~12 % low on 2-4 s cases) and slirp noise; an A/B with the old 0.5 s pause
    after durable SET cases gave slower P1 GETs (c8 P1 0.41 vs 0.32 ms) but a faster c12 P16, on a host whose fsyncs
    ran 35-45 % slower that run: no guest-side cause found, nothing to fix.
  - For 7.5b: one device flush per round for all cores (QEMU's flush covers the whole image) should take a commit from
    ~10 ms to ~write + one flush (~3 ms) at c12 and carry ~4x the records per host fdatasync. Follow-up: wal-on GET
    cases at full request counts (or ~4 s each) for figures without the tick bias.
  - Test run split (after 7.5a): the lib test binary runs as 2 shards (fw_cfg `opt/sifrdb/test-shard` = `i/n`, test k
    in shard k % n; `qemu-test --shards <n>`) in `check` and `ci`'s unfiltered QEMU stages; xtask requires the shards'
    counts to add up to one total. Per shard (one `ci`, 24 CPUs, miri over every crate alongside): debug 80/84 s
    (93-111 s whole before), xapic 38/45 s, release 52/52 s; alone 46/54 s. The split exposed one order dependence
    (`wal_boot_decides_...` now blanks the victim's manifest too) and two load-sensitive reactor timing checks
    (`reactor/tests.rs:1664`, `:2433`; each failed once under load and passed alone: a follow-up for `validator`).
    The gate's second run, debug 33/45 s per shard. Its first run failed a host test,
    `e2e_crash::...a_reply_read_after_the_crash_flag...` (2 of 80 under 16 parallel copies): the fake server closed
    both directions with commands unread, so the reset could discard its `+OK`; it now closes only its side and
    reads until the writer closes (0 of 160).

### 7.5b Shared log flush

- [ ] **7.5b Shared log flush** (draft by the implementer; KVM under WSL2, slirp). New crate `crates/flushgroup`
  ([ADR 0011](decisions/0011-shared-log-flush.md)).
  - Design. Every device flush of the kernel goes through `nvme::group::flush_shared` (log batches, table and manifest
    commits, superblocks; `storage::flush_shared`). A client (4 per core: committer, flusher, compactor, a boot step)
    joins with a CAS on one state word (`seq | pending | in flight`): idle, it leads (submits on its own queue); else it
    waits for the next flush, the one in flight not counting. On completion the leader publishes the result to the
    waiters of its sequence (`fetch_max` on each client's result word, then an `AtomicWaker`-style slot) and, when
    clients joined meanwhile, submits the next flush in the same CAS and names one of them its leader (a claim bit set
    by CAS on its target, which also covers a joiner still in its CAS loop). Deviation from the ADR: the completing
    leader hands the next flush to a waiter instead of leading it itself, so a busy leader's own committer is never held
    by the others' flushes (the alternative, a lead task per core, stalls the BSP, whose tasks run only in `block_on`).
    `reactor::LoopHold`: the BSP's `block_on` does not return while the BSP has a joined flush (at most 2 s). A
    dropped leader abandons (its waiters join again); a dropped waiter panics (kernel futures are never dropped
    mid-flush; `kernel/tests/group_drop_waiter.rs`).
  - Tests: unit tests, a proptest model (released only by a flush submitted after the join, no lost wake or leader),
    loom (2-3 clients: early release, handoff incl. a tentative join named leader, overlapping completions, a reused
    slot, an error reaching each waiter, abandon; ~1 min), miri; QEMU `group_*` (shared flushes, held flush with
    permits, a failed flush, stops while leading or waiting, a dropped leader, `Next::Me`, the BSP's hold). Loom
    found a late stale result overwriting a newer one (hence `fetch_max`; 4 models fail with a plain store); the
    claim CAS for a tentative joiner came from review of the design.
  - Numbers (`bench --wal on`, one run, against `bench/baseline-wal.json`; Redis `appendfsync always`): SET c1 P1 266
    → 250 rps (Redis 250), c12 P1 684 → 1026 (1305), c1 P16 1997 → 1997 (4356), c12 P16 4671 → 11265 (17410), c8 P16
    3545 → 9822 (14191); p99 at c12 P16 53 → 23 ms (Redis 11). A host flush now carries 1.7-1.96 joins (c12 P16: 2554
    batches in 1303 device flushes); a core's flush wait is 5.3-5.7 ms (about one flush in flight plus its own).
  - Follow-ups (M9): joins per flush stay near 2, not 4: a core released by a flush seals and writes its next batch
    (0.5-0.9 ms) before it can join, so it often misses the flush handed on at once. Candidates: the new leader waits
    briefly (bounded by about a write time) while other cores have batches in flight, or the committer writes its next
    batch while the flush runs. SET c1 P16 is unchanged (one core: nothing to share).
  - Gate: `memory::dma::...pools_report_out_of_memory...` failed when it ran early (alone, or in shard 0 since the
    split): its pool still had a partly carved chunk, and LLFree refused a huge frame once while it still had some. The
    probe now carves the pool's chunks to the end first and takes frames until 8 refusals in a row. `ci --full` (end of
    M7): 15 of 15, loom and miri over every crate; debug lib shards 38/57 s.

## M8 Completing the string commands

### 8.1a Holds across cores

- [x] **8.1a Holds across cores** ([ADR 0012](decisions/0012-multi-key-writes-isolated-per-key.md)).
  - Design. The jobs, the sequencer and the holds move from `kv/lsm.rs` to `kv/jobs.rs` and exist with the log on or
    off (the log's remote queue too); the log-off fast path stays one load (`jobs::idle`) while nothing waits. A part
    (`HOLD_FLAG`) reserves a job of the hold budget (`KV_SOCKETS` x cores, apart from the 64 of reads) before it runs
    (none free: `Fail::Busy`, resent by the walk); its success becomes `Outcome::Held { n, hold, lsn }` and the job
    `Holding`, keeping its ticket until a `KV_UNHOLD` naming (id, epoch) arrives, or until the owner's log fails
    (`fail_holds`). The walk (`server::Fan`) runs parts in ascending core order; a part's answer comes at once, and
    after the last part one `KV_SYNC` per remote owner (all at once) answers when that part's LSN is durable, then the
    releases go out (retried on a full ring; also for a dead connection). The sequencer (`crates/kv/src/seq.rs`) now
    tracks every key of a command exactly (a sorted list per slot, grown fallibly, a barrier only when that fails).
  - Deviation: the brief said nothing of how the walk learns that a remote part is durable; `KV_SYNC` (a new request
    kind, answered from its own list, never queued behind a stalled request, which may wait for the very holds the
    walk releases) does it with one shared flush rather than one per core. Syncs have credits of their own
    (`SYNC_CREDITS`, from the PENDING reserve): review found that requests waiting on a hold keep their credits until
    the release, so a sync on the ordinary credits could hang (`holds_a_sync_goes_out_while_every_credit_waits_on_its_hold`
    hangs without it). A part refused for want of a hold is retried after a backoff (20 us doubling to 1 ms);
    `Sequencer::next_ready` only rechecks waiters that share a key released since its last `None`.
  - Tests: host unit tests and a proptest of the sequencer against its rule (`decisions_equal_the_rule`); QEMU
    `holds_*` (order from core 0 and core 2, a GET on a held key with and without the log, readers on another core
    never see a new then b old, six keys not a barrier, a part behind a table read, a stalled remote request and a
    parked local write, FLUSHALL racing a DEL with both orders forced, holds at their budget, a dead connection
    mid-walk, the owner's and the requester's log failing, walks from every core at once).
  - Numbers (`bench --repeat 3`, medians, log off, `--net user`, 23e528b against this task): c12 P16 SET 184k, GET 188k,
    PING 480k rps on both; c12 P1 SET 26.6k / 25.7k (-3.6 %), GET 26.6k on both. PING, which runs no changed code,
    moves by up to 7 %: no slowdown shows above the noise (a cost of about 2 % or less would not show).
  - Two LSM bugs from 7.4b-i, found by a `ci` failure of `lsm_disk_full_only_beyond_the_area_*` (not caused by the
    holds, only exposed by their timing): a flush stalled behind a compaction that finds no room, with no cleanup
    worth it (its deletes wait in the stalled store), restarted that compaction forever; the stall is now waived
    for that one flush (`stall_waivers`). A compaction abandoned as stale by a FLUSHALL did not
    reclaim the removed tables only its inputs held, so with nothing else running the core stayed full; it reclaims
    at its end now.

### 8.1b MSET, MSETNX

- [x] **8.1b MSET, MSETNX** ([ADR 0012](decisions/0012-multi-key-writes-isolated-per-key.md)).
  - Design. MSET is a walk of 8.1a with values: each core stages all its pairs (memory, log room), logs them as one
    record (`redo::SetMany`, so a crash keeps all of a core's part or none) and applies them. MSETNX over several cores
    makes two passes: checks take the holds in ascending order (`Op::NoneExist`; the first key found answers `:0` and
    ends the walk), then the writes go out one core at a time, run by the very jobs that hold the keys
    (`jobs::begin_apply`, `kv::apply_held`). An apply is never queued behind stalled requests (they may wait for its
    hold), and has reserved credits of its own (`APPLY_CREDITS`), apart from the syncs'.
  - Departure from the ADR's wording ("every multi-key write holds"), not from its guarantee: a write whose keys all
    have one owner takes no hold. It runs there as one command, which nothing on that core can interleave with.
  - Liveness gaps found on the way, each with a test that hung before its fix. A: a part parked for room was never
    answered when its core's log failed. B: a large record starved behind steady small writes, since parked jobs
    were kicked only after a batch completed (now also right after one is sealed, when the next is empty). C: a part
    parked for a flush was never answered when a compaction broke the engine.
  - Review found that the kick after a seal (gap B) could fail the log: a second record of about 8 MiB drained the
    core's DMA pool before the sealed batch was submitted, and its first command found no page for its PRP list
    (reproduced for a stalled request, a parked part and during a flush). Now a batch buffer that finds too few pages
    gives back what it took; the block pool is 24 MiB (12 chunks); and batches leave `wal::POOL_RESERVE`, 1352
    pages: 63 PRP lists (a full queue), 2 x 64 write pages (flusher, compactor) and 9 x 129 read pages (8 readers,
    compactor). For that bound, large blocks are now read 128 pages at a time (one command each, as before). Two
    batches of 2057 pages plus the reserve fit the cap (const assert), so only a machine out of memory makes a batch
    wait; the end of the batch in flight then runs it, and a record the pool could not hold even alone is refused
    (`-OOM`), since the pool never shrinks and small writes would keep it waiting.
  - Also: a parked multi-key job runs again with the table states it has read (it went back to a reader each time and
    could lose its room to small writes); MSETNX's check refuses on a failed log or a broken engine.
  - Tests: host unit tests and a proptest against a model with replay (`crates/kv/tests/mset.rs`); the fuzz target
    `kv_redo` (decoder and replay, with small caps and frozen stores); QEMU `mset_*` (48) and the gap tests in `holds_*` and `lsm_*`; `e2e`: replies and
    errors through redis-cli, readers that never see a new value then an old one; the crash loop writes both and checks
    that a core's share survives whole or not at all (long runs must split a write), with key owners computed from the
    superblock's hash seed (`owner_of`, a copy of `crates/shard`'s hash for short keys, compared with the guest's
    `KEYS` order at every verification).
  - Benchmark (`--net user`, against 2b0d734): no slowdown. WAL off, 12 clients P16: SET 142k/s against 143k, GET 146k
    against 148k; P1 within 3 %. WAL on, GET within 5 %. Durable SET looked 13-16 % slower in the usual runs, so it was
    measured again in 10 alternating pairs, medians: c12 P1 1109/s against 1093, c8 P16 9618 against 9852, c12 P16
    11677 against 11678, with the same records per batch and flushes. Single pairs differ by up to 1.8x, following the
    host's flush time (5 to 10 ms): compare durable SETs only in alternating pairs.
  - `bench`: the key fill now proves each connection with a PING (`connect_served`). A connect that landed while the
    previous case's sockets were closing was reset and ended the run (2 of 3 long runs before, 0 of 3 after).
  - Follow-ups: a large all-local write left in its socket by `wal_busy` (a single SET too) can still starve behind
    small writes, and so can a large one-key write that must read the tables first (SETNX, GETSET, APPEND: each retry
    reads again); xtask could depend on `shard` and `wal` by path instead of copying the hash.

### 8.1c MGET

- [x] **8.1c MGET** ([ADR 0012](decisions/0012-multi-key-writes-isolated-per-key.md)).
  - Design. No holds: each owner answers for its keys at once, atomic on that core; the whole may straddle a multi-key
    write. A core's part (`crates/kv`, `gather`) is one heap block: an item per key, values up to 256 bytes copied into
    it, larger ones lent, and one loan word for all of it, so 1023 lent values cost one release. Keys of one owner are
    one plain request (the connection keeps parsing); else a fan-out, its reply written from the parts in the order of
    the keys (`Reply::Many`, `Reply::Gather`), resumable at any byte.
  - Table reads: a reader reads a part's cold keys one after another, their values staying with it until the part is
    made (a key named twice is read once; a flush that ends meanwhile only adds a read). Every 64 keys or
    256 KiB it pauses until the core's next pass (`reactor::next_turn`, new: a task that wakes itself is polled again in
    the same pass, so it shares the core with other tasks but never with the network or the mesh); a fully cached MGET
    does not keep the core from either. DBSIZE's and KEYS's scans had the same flaw and use it too.
  - Memory: values read from tables and the parts' blocks (also of parts made only from memory) are charged to a budget
    of 64 MiB per core (`GATHER_CAP`), as the heap rounds them, until the part is released. 1023 values of 256 bytes
    take a block of 512 KiB; a large block whose last doubling was not needed is cut to its size. Over the budget the
    reply is `-OOM too much memory in use for MGET replies`; a part never waits for budget (it holds keys and memory: a
    deadlock). Refusals are `gather_refused=` in the LSM report.
  - Leak found by the design check and fixed first: a connection that died with some of KEYS's parts arrived and another
    not sent yet ended its fan-out without giving the arrived ones back (`abandon_unsent`).
  - A table read that finds no memory for a buffer now answers the ordinary `-OOM` error, for GET, DBSIZE and KEYS too,
    instead of `-ERR table read failed`.
  - Limits: a slow client keeps its charge while its reply drains; eight cold values of 8 MiB on one core do not fit
    (the block needs its share). A block is charged once it is made: until then at most 1 MiB over the budget.
  - Tests: host unit tests, a proptest against a model and a failing allocator (`crates/kv/tests/gather*.rs`, miri);
    QEMU `mget_*` (30) and `a_pause_*` (2, the reactor's); `e2e`: replies through redis-cli and pipelined MGETs of 1000 keys over every core.
  - Also: `crates/lsm`'s model test failed now and then ("a compaction found no room"); a bug of the test, which counted
    a stepped cleanup that ran out of room (allowed) as a refused compaction. Counted apart now, its seed kept.
  - Benchmark (WAL off, 12 clients, 64 B values, `--net user`). MGET of 10 keys: 145k keys/s against 114k for GETs with
    pipeline 10; with pipeline 10 itself 266k; MGET of 100: 444k. No slowdown of PING, SET or GET against de2fe60. GET P16
    first looked 22 % slower; with both versions pinned to fixed cores and a second VM of the old one as a control,
    every VM alternates between the same two speeds (0.39 and 0.81 ms average), the new code like the old: 27 and 23
    rounds, the controls apart as much as the versions. The cause of the two speeds is not known (M9).
  - The MSET stall the new `e2e` step showed is fixed right after, below.
- [x] **Receive stall** (a fix after 8.1c). A first request on a connection over 64 KiB with many arguments took 5 s
  (MSET of 500 pairs of 300 B or more). The server left an incomplete request in the receive ring until it was sure not
  to fit (`min_len` past the ring's size). With 44 whole segments queued (64240 bytes) and an argument ending within the
  last 1296, it waited for more, while the sender held back a segment larger than the window (silly window avoidance)
  until its persist timer: 5 s with slirp. Now a request still incomplete with less than a quarter of the ring free is
  linearized (`RX_FREE`): 5010 ms to 10 ms. The linearization buffer also doubles instead of growing by one argument.
  Also: the DMA test `pools_report_out_of_memory_apart_from_exhaustion_and_recover` failed in `ci` (twice in one run),
  a wrong assumption of the test: LLFree refuses 2 MiB frames to a core while some are free out of its reach (measured
  183 of about 1950), and they can come within reach a moment later. It starts over now. For M9: a core short of huge
  frames can thus get `OutOfMemory` with about 9 % of them still free.
  Follow-up (8.1e): those 10 ms are `linearize` parsing the request from its start for each argument (quadratic; 1000
  arguments hold the core that long); it needs a resumable parser.

### 8.1d Fair table reads

- [x] **8.1d Fair table reads.**
  - Problem: a core's 8 readers took whole jobs from one queue, and a multi-key job or a scan keeps its reader for all
    its reads: eight of them held up every one-key table read of the core (GET, INCR, APPEND, ...).
  - Design (`kernel/src/kv/lsm.rs`, "Fair reads"): two rings, short jobs (one key) and long ones (multi-key parts,
    scans). The 8 general readers serve both, in turns when both hold jobs; 4 more (`SHORT_READERS`) take only short
    ones. A push wakes one parked reader that serves the job, a short-only one first. EXISTS, DEL and MSETNX pause every
    64 keys or 256 KiB as MGET does (`gather::Pace`): with cached blocks one held the core for up to 1023 keys.
  - Memory: the DMA reserve is 1868 pages (63 PRP lists, 2 x 64 write pages, 13 x 129 read pages) instead of 1352; with
    two batches of the largest record 5982 of the pool's 6144. A core carves 4 chunks of 2 MiB at boot instead of 3.
  - Rejected: a cap on the readers long jobs use (idle readers when only long jobs run, and short ones still get only
    the rest); long jobs that serve short ones between their own reads (a job run inside another one).
  - Found by the review and a random test alike: an MGET and a GET pushed in one pass could leave the MGET queued with
    general readers parked (the reader woken for it took the GET, the one woken for the GET serves no long job). A
    reader that takes a job now wakes the next while a ring still holds one.
  - Limits: a multi-key command's part counts as long even with one key (`MGET k`). A command on a key a long job holds
    waits for that job, and so does what queues behind a barrier waiting for it. Long jobs can take all 64 jobs of a core (`MAX_JOBS`: 64 pipelined MGETs of one owner); then a cold GET finds
    none and waits.
  - Tests: `readers_*` (13): MGETs, EXISTS, DELs and scans on every general reader, a GET and an INCR answered meanwhile
    (fails without the short-only readers), both kinds in turns, one wake per job, cached multi-key jobs that let the
    devices be polled, an engine stopped or broken with both rings filled, random pushes that must leave no job beside
    a parked reader that serves it, writes, a flush and a FLUSHALL during a pause.
  - Benchmark (WAL on, 1 MiB memtable and cache per core, 300k keys of 100 B mostly on disk, 4 GET clients, old and new
    alternating with a second copy of the old one as control, medians of 4 rounds of 1 s): beside 8 clients of 200-key
    MGETs, GET p99 is 8.4 ms (old: 18.9 and 16.8 ms); with 4 MGETs pipelined per client 7.4 ms (old: 17.0 and 20.6).
    The worst round's p99 is 10 ms (old: 48). GET p50 (2.9 ms), MGET/s and GETs alone are unchanged. With 1000 B
    values nothing changes: slirp's throughput limits the MGETs, not the readers.
  - Follow-up: a reserve of jobs for one-key commands, and the order of stalled remote requests.

### 8.1e Resumable request parsing

- [x] **8.1e Resumable request parsing.**
  - Problem: a request too large for the receive ring was parsed from its start after every take, and a take was one
    argument body, or one byte of a header line: 5000-7000 parses for 1000 arguments.
  - Design (`crates/resp/src/parse.rs`): `Resume` (position of the first argument not yet whole, arguments left) and
    `parse_resumed`, with the results, errors and `min_len` of `parse` for every way a request is cut. `argv` is shared
    by all connections, so a request finished by a later call is walked once more, whole, to fill it.
  - `Resume::take` says how much may be taken without passing the request's end: what the arguments left need at least
    (6 bytes each), or an unfinished header line through its `\r`. It is no number to wait for: an error may show
    earlier, so `min_len` stays as it was.
  - Found by the implementer and the review (older than this task): a header line without end was taken byte by byte and
    rescanned each time. 66 KB from one client held the core for about 0.4 s, and could be repeated.
  - Numbers (WAL off, old and new alternating, a second copy of the old one as control): EXISTS of 1000 keys of 100 B
    12.4 -> 0.47 ms, and the p99 of a PING beside it 8 -> 0.46 ms; MSET of 500 x 200 B 9.8 -> 0.58 ms, of 500 x 900 B
    9.9 -> 0.76 ms; an endless header line 430-460 -> 0.6 ms. SET of 100 and 450 KB unchanged. GET P16: no difference
    seen, but the runs scatter too much to exclude one below about 30 %; `parse` alone is within 0.2 ns in its bench.
  - Benchmark trap: the key hash has a random seed per boot, so one fixed key is local in one VM and remote in the next
    (0.1 ms). Spread timings over many keys.
  - Tests: `parse` against `parse_resumed` for random cuts (proptest and the fuzz target), a receiver that must never
    take a byte of the next request, linear work for 1000 arguments and for a header line without end; in the kernel
    `kernel/src/kv/tests/resume.rs`, and a resumed MSET that meets a busy WAL.
  - Follow-up: the server has no listen backlog, so a connect is reset while none of its 16 sockets listens. Seen again
    in a benchmark script (about 1 fill in 10 with 8 connects at once; the cause is inferred, not traced).

### 8.1f FLUSHALL waits for its log record

- [x] **8.1f FLUSHALL waits for its log record.**
  - Bug (since 7.3b-ii, found by the design check of ADR 0013): the flusher removed a core's tables without waiting for
    the FLUSHALL's record to be durable. After a crash in between, the log had no FLUSHALL and the tables were gone:
    everything flushed was lost, and a replayed APPEND kept only its tail. The same after a failed log write, where the
    client was told the FLUSHALL had failed. No FLUSHALL in that window had been acknowledged.
  - Fix (`kernel/src/kv/lsm.rs`): the FLUSHALL's LSN is kept with the request (`drop_lsn`), and `drop_tables` waits for
    it as `flush_one` waits for a store's last record. With a failed log the tables stay and the flusher sleeps; the
    restart brings the data back.
  - Test: `lsm_flushall_keeps_the_tables_until_its_record_is_durable` (log held, then failed, then durable; a local and
    a remote core); it fails without the fix. No other write runs in that window: the FLUSHALL holds every key until it
    is durable.
  - Recovery had a narrower form (found by the review): a replayed FLUSHALL may be only in the device's volatile cache,
    so `remove_tables_now` flushes the device first. `lsm_a_replayed_flushall_removes_the_tables_at_boot` runs that path
    (nothing did before) but not the power loss itself, which QEMU cannot cut.
  - Follow-up: the crash loop of `e2e` runs no FLUSHALL.

### 8.2a-i Expiry in tables

- [x] **8.2a-i Expiry in tables** (host crates; the kernel passes `KeepAll` and no clock until 8.2b).
  - Formats ([ADR 0013](decisions/0013-key-expiry-data-model.md)): table version 2 (an entry's tag carries a flag, 8
    expiry bytes after the key), the number of expiring entries and their smallest and largest expiry in the footer and
    the manifest's add-table edit, superblock version 3. Older images are refused.
  - Drop rule (`crates/lsm/src/compact.rs`, `ExpiryRule`): the merge judges the newest version of a key only; an expired
    one the caller lets go becomes a tombstone, then the tombstone rule applies. An output split forgets the decision
    and judges again.
  - Speed without expiries (host benches, old and new alternating, old as control): the first version cost 5 % in
    merges and 25 % in a cached hit: `decode_entry` was no longer inlined, and the merge built whole values to compare
    keys. After the fixes a cached hit is 65 ns (old 72) and mixed keys 77 (85), a merge 112 ms (113), a flush 1-3 %
    slower (values of 63 to 126 bytes need a two-byte tag).
  - In the kernel (`bench --wal on`, old and new alternating, two rounds): every case within the runs' scatter. GET P16
    with 12 clients over 500k keys, the case that reads tables: old 165 and 178, new 160 and 160 thousand/s; two rounds
    cannot tell that from noise.
  - Tests: `crates/lsm/tests/expiry.rs` and `expiry_merge.rs` (random merges under a moving clock and a rule that
    changes its answer, both cleanup modes, resume, splits), crash sweeps, the format's literal bytes. The old golden
    test checked a CRC that did not change with the format; it now compares bytes and a hash.
  - Not caught by any test: size bounds in `emit` and split flushes that forget the 8 bytes (hidden by the varint
    allowance; `entry_pages` itself is pinned).
  - Follow-ups for 8.2b: `cleanup_worth` counts entries that expire after a shadow-mode cleanup ran against them as new
    (a wasted pass per table, more after a compaction lowers `cleaned`): key the baseline on table ids. A compactor
    stuck on a full core waits for a change event, but expiry makes a cleanup worthwhile by time alone: it needs a
    timer.

### 8.2a-ii Expiry in the store

- [x] **8.2a-ii Expiry in the store** (`crates/kv`; the kernel passes `NOW = 0` until 8.2b, so nothing expires).
  - Value header: expiry `u64`, and `len`, `refs`, `cap` as `u32`, in the same 24 bytes. The expiry may change while the
    value is lent: other cores read only the length and the bytes.
  - `execute` takes the time and judges the newest copy once: an expired one is absent and hides older ones. `Op::Expire`
    (EXPIRE, PERSIST) and SET with an expiry exist in the store; no command reaches them before 8.3.
  - Log: `SetEx` (6) and `Expire` (7). Sharper than ADR 0013: an `Append` is logged only over a live base, any other
    APPEND logs `Set`, so a relative record always had its base when written. Replay restores and never judges.
  - Drop rule for flushes (`Memtables::to_table`: no newer memtable has the key) and its part for compactions
    (`has_entry`).
  - Speed without expiries (host): the first version made a logged APPEND slower (17.6 -> 27.2 ns in cache; the rare path's
    call slowed the common one; now 18.6). Other commands about 1 ns more in cache, GETSET 2.
  - In the kernel (`bench`, WAL off, old and new alternating, three rounds): the medians agree within the scatter (GET P16
    with 12 clients 185 -> 178 thousand/s, SET 181 -> 178). One new round had two slow GET cases (2.9 instead of 4.7 and 18 instead
    of 25 thousand/s) that the other two did not repeat. The matrix has no APPEND.
  - Benchmark trap: `crates/kv/tests/bench.rs` over 100k keys mostly measures how far the CPU overlaps independent cache
    misses, which shifts with code layout (GET 29-32 -> 37-42 ns there, equal when each operation is serialized). Judge
    with a serialized or in-cache loop.
  - Tests: a model (random commands, a moving clock, flushes and compactions cut at any step, FLUSHALL, crashes that lose
    the log's tail; replies and stored copies compared with an oracle), every multi-key command over all combinations
    of copies, every allocation and the log refused in turn, records cut at every length, a reader on another thread
    while the expiry changes; miri. Not modelled: a flush that restarts or splits, a full store.
  - For 8.2b (most compile silently if forgotten): the kernel drops a table value's expiry in `lsm.rs` (`table_state`, the
    cached path), `gather.rs` (`read`) and `jobs.rs` (`Bits`: judge when the command runs); `list_keys` must skip
    expired keys; `build_table` must call `to_table`, after checking the generation for each entry; `KeepAll` goes. The
    drop rules must use the commands' cached time, never a fresher one, and refuse while a FLUSHALL's removal waits;
    `may_drop` may borrow the store, not the engine.
  - For 8.3: `with_args`, `with_request` and `request_keys` for `Expire`; `mem_growth` for it; an expiry in the past is a
    delete, so a full disk must take it.

### 8.2b-i Clock

- [x] **8.2b-i Clock** (the kernel's time for key expiry; table reads and drops still ignore expiries: 8.2b-ii and
  8.2b-iii).
  - Wall clock (`kernel/src/time/wall.rs`, logic in `crates/timeconv`: `pvclock`, `rtc`, `civil`, `wall`): one reading
    at boot, between `memory::init` and the per-CPU setup. KVM's (found by CPUID only, also at the moved leaf base;
    the system-time MSR is switched off again after the reading) when its value is plausible (2020 to 2200), else
    the CMOS RTC's, else the boot fails. The RTC is always read: a difference above 2 minutes only warns (an RTC in
    local time is the likelier cause). The base is computed from one TSC value for KVM's system time and for
    `time::now`, so no time passes between two readings.
  - Cached time (`reactor::now_ms`, Unix ms): set at the top of every pass from the pass's one clock reading, which
    its timers and the idle logic now share (a timer that comes due inside a pass fires in the next one; the sleep
    re-check still reads fresh). Never 0, never lowered. `block_on` refreshes before each poll of its future;
    `run_on` bodies and the boot CPU outside `block_on` may see a stale value (`refresh_now`).
  - Commands judge by it (`kv::run`, MGET's reads, scans, KEYS over the memtable), log on and off.
  - Measured: KVM's clock is 1.3 to 1.5 s ahead of the RTC's reading under QEMU (the RTC base can be up to 2 s late,
    not 1: whole seconds, and QEMU's own second boundary); drift of `time::now` against kvmclock -9 to -11 ppm
    (0.9 s a day; the host's clock is steered, ours is the raw TSC at the leaf's frequency; not looked into); E2E
    sees the guest 2 to 5 ms behind the host when its boot line arrives (window: 2 s behind to 0.5 s ahead).
  - Speed (`bench`, WAL off, old and new alternating, three rounds): every case's median equal (GET P16 with 12
    clients 184.5 and 184.5 thousand/s, SET 184.5 and 184.5, PING 479.7 and 479.7). A busy pass now reads the clock
    once where it read it only with a timer armed; an idle pass still once.
  - Tests: host (pvclock scaling against a 128-bit model and literal vectors, RTC decode over every hour byte and
    mode, the read procedure and its give-up rule as pure steps, dates, the choice over a grid of sources), kernel
    (both sources agree, version retry, a second reading, the cached time per pass, in nested passes and in
    `block_on`, a key's expiry with the log on and off, on every owner core incl. the boot CPU, KEYS and scans), E2E.
    8 of 8 mutations caught. Not tested: `now_ms` between `wall::init` and `reactor::init` with a real base.
  - Validation (full runs repeated, 14 on KVM): `an_idle_core_collects_remote_frees` failed 3 times (alone 7 of 60;
    before this task 2 of 60). The test looked at the AP in a tight loop, so the AP went to sleep (and collected)
    only when a stall of its vCPU looked like an idle period; the idle period is now measured between the tops of
    passes, where a stall followed by work no longer counts. The test now leaves the AP idle between looks
    (40 of 40 alone).
  - `ci`'s harness self-test ran the lib's tests in one VM: 119 s of its 120 s on a quiet machine, a timeout under
    `ci`'s load (once here). It now runs in two shards like the other stages; the shard with the deliberate failure
    must fail and the other pass.
  - Found on the way, not fixed: the release kernel tests fail when run in one VM instead of two shards
    (`memory_returns_to_llfree_after_a_burst`, also before this task; `ci` only runs them sharded).
    `lsm_disk_full_only_beyond_the_area_deletes_and_flushall_then` fails now and then, also before this task (1 of
    6 full debug runs: writes stayed refused for 10 s with a frozen store that never flushed and no cleanup; never
    alone in 20): to investigate. `mset_of_the_largest_request` timed out once in `recover` under TCG, not repeated.

### 8.2b-ii Expiry in the kernel's reads

- [x] **8.2b-ii Reads** (kernel only; `crates/kv` exports `expired`). A table value's expiry now reaches the store at
  every read; flush and compaction still keep expired entries (8.2b-iii).
  - Point reads (`lsm::table_state`): the cached and the device path hand `TableState::Value { data, expiry }`; a
    one-key job runs inside that call, so `exec` judges at the run's own time. The cached path judges before it
    copies: an expired value (up to 8 MiB) is not copied and cannot answer `-OOM` for a nil.
  - MGET's reads (`gather::read`): a value expired at the read is nil without copy or charge; a live one keeps its
    expiry and is judged again when the part is built.
  - Multi-key DEL, EXISTS and MSETNX's check keep one bit per key across awaits and retries. A value expired at
    the read is noted absent (true for good: the cached time never goes back); a live one as existing, and the job
    keeps the smallest expiry of those (`Job::min_expiry`). `jobs::bits`, the one place every run takes its notes
    from, forgets the notes of existing values once that time is reached; the run then answers `Read` and those keys
    are read again (`JobStats::stale_bits` counts it; at most once per key with an expiry).
  - KEYS and DBSIZE over tables were right already (`kvstore::scan` judges); pinned by a kernel test.
  - Test clock: `time::wall::advance_for_test` (test builds only) moves the wall clock forward for every core, so no
    test races a flush against a real TTL.
  - Speed (`bench --wal on`, old and new alternating, five rounds; the host was noisy: PING, which the change does
    not touch, ranged from 237 to 400 thousand/s on one kernel): GET P16 with 12 clients over 500k keys, the case
    that reads tables, median 108.9 -> 129.6 thousand/s. GET P16 with 12 clients over 100k keys (memtable hits, code
    without a change) took one of two values on both kernels, 141 or 120: old 4 and 1 times, new 2 and 3 times; two
    rounds with the WAL off showed the same two values on the old kernel (143, 126; new 141, 141). No slowdown
    that the runs can show.
  - Tests (`kernel/src/kv/tests/expiry.rs`, about 1.5 s): every command over a key that lives only in a table (from
    the device, from the cache, cache off; from the owner and from another core), an expired value hiding an older
    copy, the expiry passing between a job's read and its run, while it is parked for room, twice in one job and
    exactly at the boundary, replay after a restart. Mutations: 11 by the implementer and 8 by the test engineer,
    all caught. Not tested: a one-key read from the device exactly at the boundary (it would race the real clock).
  - Seen once: the host test `open_and_echo_classify_refusals_mismatches_and_echoes` (`xtask/src/e2e.rs`) failed
    with EINTR on its probe read, then passed 6 of 6.

### 8.2b-iii Drops

- [x] **8.2b-iii Drops** (kernel; `crates/kv`: `to_table` takes the store being flushed). Flush and compaction turn
  an expired value into a tombstone under ADR 0013's rule; a cleanup's worth still counts no expired entries
  (8.2b-iv, split off this task with the baseline and the timer).
  - The rule, checked in one synchronous stretch with the decision (`lsm.rs`, module docs "Expiry"): expired by the
    core's cached time, no (newer) memtable entry for the key, no FLUSHALL waiting for its table removal. A refusal
    keeps the value. A decision to drop stays right until the commit: the clock never goes back, so no later command
    sees the value alive or logs a record relative to it.
  - Flush (`flush_value`, `judge_expired`): each expired entry is judged once, before its first add, and the answer is
    kept across that add's retries. `Memtables::to_table` answers only for the oldest frozen store (pointer
    identity), so a store a FLUSHALL dropped is never judged against the stores after it. The pending-removal check
    is a defence here: nothing freezes while a removal waits.
  - Compaction (`Drops`, an `lsm::ExpiryRule` built for every step inside the step's borrow): the time and
    `drop_tables` of that moment; it asks the store per expired key. The removal check is needed although a FLUSHALL
    makes a compaction stale: staleness is looked at only at a yield, and a small compaction (or a cleanup's range)
    that began before the FLUSHALL commits without one; a crash before the FLUSHALL's record is durable would
    replay a relative record without its base.
  - Borrow order: the LSM state may hold the store's borrow inside its own, never the other way round (written at
    both helpers).
  - Counters: `flush_expired`, `compact_expired` (committed work), `expiry_kept`, `expiry_held` (refusals; they count
    questions, also of work abandoned later).
  - Speed (`bench --wal on`, old and new alternating, three rounds; no key has an expiry, so this is the cost for
    the others: one compare per flushed entry): the medians agree in every GET and PING case (GET P16 with 12
    clients 184.5 and 184.5 thousand/s, over 500k keys 165.4 and 165.4) and the fill of 400k keys, where the flushes
    run, took 30.3 to 31.3 s old and 30.1, 31.1 and 45.2 s new. That one new round was slow throughout (SET P16 with
    8 clients 5.5 thousand/s against 9.8 old, 8.5 and 10.6 in the other two), also in SET cases that ran no flush
    or compaction, where none of the changed code runs: taken as the host's disk. The timed cases themselves run no
    flush.
  - Tests (`kernel/src/kv/tests/expiry.rs`, 19 new; `crates/kv/tests/expiry.rs`): drops by a flush and by
    a compaction, with the older copy still hidden after a restart; a PERSIST or an APPEND in a memtable keeps the
    base through a flush, a compaction and a compaction after a reboot (a restart then reads the right value: with
    the rule broken the key is lost, or the APPEND reads as its own bytes); a FLUSHALL waiting (log held, the
    compaction commits, the log fails, restart), a second FLUSHALL, one after a flush's finish, a compaction stale
    at a yield; a cleanup in merge and in shadow mode; a value larger than a page across the add's retries; the
    boundary (`now == expiry`) and the cached time against the fresh clock in a flush. Mutations: 6 by the
    implementer, 8 by the test engineer; one survived as equivalent (the generation check in `judge_expired`:
    `drop_tables` is set alongside, and `to_table`'s identity check backs it).
  - Not tested in the kernel: a flush that starts over in a larger extent with expired entries (no kernel test
    reaches `Flush::restart`); the cached time against the fresh clock in a compaction (every merge step follows a
    device read); judging again at an output split (host only, `crates/lsm/tests/expiry_merge.rs`).
  - Known, not fixed: a split flush part's filter is sized before values become tombstones (`flush.rs`; the
    false-positive rate only).
  - Follow-up for 8.3: TTL commands in the e2e crash loop, the first end-to-end test of this rule.

### 8.2b-iv Cleanup by expiry

- [x] **8.2b-iv Cleanup by expiry** (`crates/lsm`, a few call sites in the kernel; the timer was split off as
  8.2b-v). A cleanup's worth counts expired entries in the kernel (`deletes_worth` at `reactor::now_ms()`, the
  drop rule's time), and what a shadow-mode cleanup already ran against is kept per table by the engine, no longer
  as a tombstone count in the kernel (a count cannot tell entries that expire after a pass ran against their table
  from new ones: a wasted pass per table).
  - Baseline (`compact.rs`, module docs "Baseline"): `OpenTable::cleaned`, set for the tables above the bottom level
    when a shadow-mode cleanup ends; `Engine::cleanup_new(now)` counts the deletes of the unflagged tables only.
    Applied by the engine where commits are installed: a pick above the bottom flags its outputs if every input
    was flagged; a mixed pick keeps a tombstone credit so only the new ones count; a merge-mode step, a change of
    the deepest level holding tables and a removal forget everything; a shadow-mode end that emptied its own
    bottom level sets nothing. In memory only: after a restart everything counts as new.
  - A resumed pass flags only the tables its first begin saw (`OpenTable::in_pass`): tables flushed during an
    abandoned pass are in the resumed one's set, but the ranges done before never ran against them. Not by ids:
    they are taken when a flush or an output begins, not at its commit.
  - No resume after merge-mode steps (`Compaction::cleanup_resume` is `None`): the merged ranges hold copies of
    the tables above, which a shadow-mode resume would skip; the next cleanup starts over.
  - A pick into the bottom level keeps the flags and counts nothing. Tried and dropped: forgetting the flags (a
    pass over every bottom table they overlap each time L0's oldest table goes down on a full core), and counting
    the flagged deletes up to the entries that moved (`lsm_disk_full_only_beyond…` then ran 2 to 3 cleanups before
    writes came back instead of 1, one of them 94 steps and 1.3 s that freed nothing, while the store with the real
    deletes was not frozen). So the baseline may hide bottom copies, at most `Engine::cleanup_moved` of them, as
    the count baseline did; they go when the flagged table is compacted down or with the next cleanup.
  - Without expiry the worth is as before except where the count was wrong (a resume after a flush, the merge
    resume). E2E overwrite run: levels within 1.26x (before 1.26x to 1.28x), no `-ERR disk full`.
  - Speed (`bench --wal on`, old and new alternating, three rounds; the benchmark never fills a core, so this
    only checks that nothing moved): every GET and PING median equal (GET P16 with 12 clients 184.5 and 184.4
    thousand/s, over 500k keys 165.4 and 165.4). The SET cases and the fills scattered with the host's disk on both
    kernels (SET P16 with 12 clients: old 12.8, 5.5, 10.6; new 13.7, 13.7, 12.8; one fill of 400k keys took 45.9 s
    on the new kernel against 29.3 to 30.5 s in the other five, one fill of 100k keys 13.9 s on the old against
    7.1 to 7.9 s).
  - `lsm_disk_full_only_beyond…`, 12 runs alone on each kernel, alternating: all passed; writes came back after
    one cleanup in 8 runs and after two in 4, on both.
  - Tests: `crates/lsm/tests/baseline.rs` (each rule alone on three levels; random flushes, picks, cleanups in both
    modes cut at any step and resumed as the kernel does, removals, a moving clock, with two properties after
    every operation: nothing a cleanup ran against counts as new at any later time, and the flagged tables hold no
    more keys of the bottom level than entries moved under them), kernel (`tests/expiry.rs`: a full core gets room
    again once a table's entries expired; no second pass over a table already run against, with a control that
    does begin one; a FLUSHALL forgets; a table flushed during an abandoned pass stays unflagged). Mutations: 7 and
    4 by the implementer, 1 by me, all caught. Not tested in the kernel: `cleanup_moved`, a chain of resumes; two
    kernel tests steer the second cleanup's mode by geometry (the precondition is asserted from the code).
  - For 8.2b-v (from the design check): arm only while the core is full and the compactor may run (`may` without
    the stuck term, incl. `is_poisoned`); the next wake is the smallest `max_expiry` after the cached time of the
    last attempt among the unflagged tables above the bottom with expiring entries; a wake clears `compact_stuck`
    and sets `compact_want`; cap the `Sleep` (an hour, then look again); the wall-to-monotonic conversion goes
    into `crates/timeconv` and subtracts the tests' clock advance; a ready `Sleep` with the cached time still
    behind wakes itself; `compactions_refused` must not grow per wake. Tests: the timer armed and `now < t`
    asserted before waiting (a counter for arming), seconds of margin for TCG, an expiry of `u64::MAX` leaves the
    core sleeping, one attempt per expiry.
  - Found, fixed in 8.2b-v: `lapic.rs` arms the TSC deadline with `wrapping_add` of a saturated count, so a deadline
    about 195 years out wraps into the past and the timer fires at every sleep (no caller reached it).

### 8.2b-v Compactor timer

- [x] **8.2b-v Compactor timer** (`kernel/src/kv/lsm.rs`, `crates/lsm`, `crates/timeconv`, `kernel/src/cpu/lapic.rs`).
  On a full core an expiry can make a cleanup worth it by time alone, and nothing woke the compactor: writes stayed
  refused until the next change event. `admit` relied on it too (it does not freeze when a cleanup is due already).
  - While the core is full the parked compactor holds a `Sleep` for `Engine::cleanup_next_expiry(looked_at)`: the
    smallest `max_expiry` after its last look among the tables `cleanup_new` counts. When it has passed (by the cached
    time) the worth is judged once, with the active store's entries when no store waits. Worth it: `compact_stuck`
    is cleared and one `compact_one` runs (`expiry_wakes`). Not worth it: nothing is attempted, the timer moves on. So
    each expiry costs at most one attempt; `compactions_refused` grows only for an attempt that was worth making.
  - Becoming full resets `looked_at` to 0: the run that made the core full did not weigh the active store's deletes.
  - The `Sleep` is keyed by its monotonic deadline (`time::wall::instant_of_ms`, the exact inverse of the wall clock). A
    deadline that passed while the pass's cached time is still behind waits with `next_turn`, not a self-wake.
  - The cap of the 8.2b-iv notes sits in `arm_oneshot` instead of the compactor (`MAX_ONESHOT`, 10 minutes, both timer
    modes): the reactor arms again after an early fire, as it already did in count mode. This fixes the wrap of far
    deadlines for every caller.
  - Not full: no timer and no table walk, one branch per compactor poll. No request path changed.
  - Speed: `bench --wal on`, three alternating rounds on a noisy host, was not conclusive (GET P16 with 12 clients: old
    141, 141, 141 thousand/s, new 120, 137, 137; over 500k keys old 114, 114, 109, new 130, 107, 107; other cases
    scattered both ways). That GET case (100k keys) again with both kernels booted side by side, 3 boots of 8
    alternating pairs: median 133.2 on both, mean 131.5 and 131.1. The 500k case was not repeated so. The benchmark never
    fills a core, so the timer itself is not measured. Timer tests repeated 8 to 16 times (debug and release): no failure.
  - Tests: host (`timeconv`: the inverse exact on both sides of a millisecond, against `unix_ms` on random values; `lsm`:
    `cleanup_new` changes at `cleanup_next_expiry` and at no time before, after every operation of the random run),
    kernel (`expiry_a_timer…` and its neighbours in `tests/expiry.rs`: a sleeping core woken by its LAPIC timer alone
    cleans up and takes writes again; deletes and expiries only together worth it; a first expiry not worth it;
    refused for room: one attempt; an expiry during a compaction; no timer when not full, flagged, broken, held,
    after a FLUSHALL or for `u64::MAX`), LAPIC and reactor (a `Sleep` centuries away leaves the core asleep). Mutations:
    6 by the implementer, 9 by the test engineer; one survived (`compact_stuck` not cleared by a look), equivalent on
    every path the tests can reach.
  - Not tested: two paths where that clear matters (a full manifest on a non-forced commit, the `compact_cleanup`
    retry); a pass with more than 16 pauses queued or 256 timers armed (the compactor is then polled up to the task
    budget in that pass, each time with a table walk); most timer tests run on the boot CPU.
  - Found, not fixed: `expiry_a_cached_table_value_read_exactly_at_its_expiry_is_not_copied` is flaky under TCG (a GET
    must finish within one millisecond in one of 32 tries): 2 of 9 runs failed before this task, 3 of 9 with it. A full
    core stuck after a forced pick with no store waiting does not judge the active store's deletes until the next DEL
    (not time related).
