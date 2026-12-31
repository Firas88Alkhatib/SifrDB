# Review checklist

What code reviews of SifrDB keep finding. `kernel-implementer` and `test-engineer` read this before starting a task, so
these issues are fixed before review instead of after it. Add an item when a review finds a new kind of issue twice.

## Soundness
- No `&mut` that can alias: interrupt handlers on the same core, a callback that re-enters, a core that serves
  `smp::run_on` calls while it waits. List every path back into the function and block or test each one.
- Every `unsafe` block has a `// SAFETY:` comment whose invariant actually holds on every path, including error and
  timeout paths (freed memory another core may still read after a timeout: leak it instead).
- Cross-core data: say which `Release` pairs with which `Acquire`, and test it (loom for `crates/*`, mutation checks in
  the kernel). x2APIC WRMSR needs `mfence; lfence` before it.
- Readiness flags: publish everything a flag promises (e.g. "online for calls") before the flag that others wait on.
- Partial failure in a multi-step operation releases what it already took (slots, frames, claims).
- A `Drop` whose body can be re-entered through another pointer (runtime callbacks from a dropped future) is UB under
  Stacked Borrows (the `&mut self` protector): expose a `&self` shutdown, and miri-test re-entry.
- A software cache of hardware state (e.g. the LAPIC's armed deadline) is invalidated by every writer of that state:
  key it on a counter the hardware wrapper bumps, never on a heuristic.
- Safe APIs must not let a device write arbitrary memory (bus master, DMA address registers) or move a mapped BAR:
  make those operations `unsafe` with a contract.
- Memory a device writes has no live CPU reference (`&`/`&mut`) while the device owns it: lend it (`into_raw`) or reach
  it only through raw pointers with volatile access; docs of every DMA handle say which.
- A `'static` borrow made up over per-core memory that gets reused is never reachable as `&mut T<'static>` from safe
  code (`mem::swap` moves it out): hand it out through higher-ranked lifetimes (closures, `'_` parameters).
- Raw pointers lent into a buffer that a third-party crate holds as `&mut [T]` are invalidated by every reborrow of that
  buffer under Stacked Borrows, even with no write: lend only from memory we own and reach only through raw pointers.
- Memory accounting and size limits include the allocator's rounding (`heap::footprint`: the size class, or the
  power-of-two page run above 64 KiB).
- Every hook that runs inside the run loop (mesh callback, task, device poll) refuses `block_on`, with an
  expected-panic test.
- Teardown undoes every enable that init did (bus master, MSI-X, decode), so a later init starts from the state its
  SAFETY comments assume.
- A validator of a peer's protocol (a device's used ring) rejects every state the peer cannot legitimately complete,
  including driver-side states not yet handed over (pushed but unpublished); docs claim no more than the checks do.
- A spec formula encoded in both the code and its test fake (or taken from a crate) is checked against an independent
  implementation (Linux, FreeBSD), and QEMU's topology covers the non-trivial case (bridges, bus > 0, start bus > 0).
- Code that only works on one core, or by coincidence (a selector value that happens to match, a dependency feature
  that is off), gets a compile-time or runtime assertion.

## API
- Errors that need different handling get different variants: "retry later" (full, busy) is not "caller bug" (no such
  core, not ready). No overloaded `0` or `None`.
- Bounds and limits (`MAX_CPUS`, capacities) are checked once at init with an error, not reported as a misleading
  runtime error later.

- Admission limits (queue room, credits) are per peer, never global: one slow peer must not block traffic from the
  others. A sleep re-check must ignore inputs the loop will refuse to read, or the core busy-spins.
- A loop that serves several clients from a shared admission budget rotates its start point each pass and caps what
  one client can hold.
- Per-peer backpressure must not create a wait-for cycle: stopping reads from peer P must never depend on P reading
  us (reserve reply room by credit; a timed-out request keeps its credit until its late reply is read).
- No fixed sleeps before asserting a cross-core effect in tests: poll with a deadline (TCG is ~10-50x slower).

## Hot path
- No allocation, no locks, no false sharing: check the actual layout (offsets, alignment) with a test, not only the
  intent. A 64-byte item must start on a 64-byte boundary.
- No needless reads of another core's cache line (e.g. refresh a cached index only when the cache can't satisfy the
  request, clamped to capacity).
- Large state is built in its final home (heap, allocated in place), never moved through a stack frame; every function
  stays within the xtask frame budget (16 KiB).
- Fixed-capacity results returned by value: check `size_of` and per-call initialisation at the capacity production uses,
  not the one the benchmark uses.
- Every accepted input size has an output path: a limit on what we accept (e.g. 16 MiB values) needs a matching
  streaming path on the reply side.
- Make bounds visible to LLVM (`min(N)`, masks) so the hot path has no panic branch.

## Tests
- Non-vacuous: assert loops ran, that ≥ 2 cores took part (QEMU runs `-smp 4`), and that a fault fired at the expected
  address.
- Concurrency tests make cores collide on purpose (barrier before each phase) and are heavy enough to fail without the
  lock or ordering they test; prove it once by removing it.
- Error, timeout and "not ready / before init" paths have tests. Permanent state in a shared test binary (poisoned
  slots) is isolated and documented.
- An expected-panic test matches text unique to the check it targets, not a prefix shared with other panics of the same
  function; removing the check must make it fail.
- A measurement in a closed loop with a device separates driver time from time waiting on the device (count full-queue
  retries); otherwise the figure is the device's throughput.
- Timing bounds come from measurement under KVM and TCG; measurements are logged, not asserted tightly.

## Gates and tooling
- A gate stage positively confirms the work was done (test counts, "N passed, 0 filtered"), not only an exit status:
  a skipped or filtered-out run must not pass silently.
- Cached build outputs are reused only on an exact identity match with their inputs (stamp or hash), never on mtime
  ordering: concurrent runs rewrite inputs while others read them.
- Concurrent runs (two agents, parallel stages) never share writable files: per-run names for logs, OVMF vars, temp
  images.
- A host-side service VM that never exits by itself is bound to the parent's life (PDEATHSIG or `timeout`), not only to
  `Drop`: a killed xtask must not leave it running.
- The boot path of every image `xtask run` uses (debug and release) is exercised by a test, not only the test images.

## Docs and hygiene
- Roadmap "Done" notes: test counts and measured numbers match the code at commit time; no stale follow-ups (remove
  ones the task finished).
- Comments match the code (wording like "higher-half", preemption bounds, which side writes what).
- Lines ≤ 120 columns in code and docs.
- Test-only hooks are `#[cfg(test)]` and listed in the report; don't widen module visibility for a test (re-export the
  hook under `cfg(test)` instead).
- New dependency or feature flag: named in the task plan and approved by the author; say why in `Cargo.toml`.
- Results merged from an older document keep their own setup tag (network, VM shape); comparisons check that tag, not
  the new document's header.
- Unit tests of a host-wide resource (a lock, a tap device) use a scratch instance; a test that silently passes when
  the real resource is absent or busy tests nothing.
- A counter that a gate or e2e check relies on counts exactly the event the check claims, not a superset (e.g. ARP
  copies counted as steered TCP frames).
- An app state change that takes a socket out of service (close, drain finished) schedules the app's next run itself
  (`dirty` or a deadline): a sleeping core runs the app only on ingress or a deadline.
- Every reason a sleep is called off (device can't arm, past deadline, re-check found work) is counted, so a core that
  never sleeps is visible.
- Multi-threaded tests fail instead of hanging: every side sets the shared stop flag on exit, including by panic (a
  drop guard), and every wait checks it.
- Whether DMA memory is leaked or rebuilt after a command is decided by one flag, and every error path after the
  doorbell sets it, including paths that look unreachable.
- An optional device probed during boot has a bounded total wait, so it cannot delay the core service (the network).
- A test server records what it served before it answers (a client that read the answer may check the record at once).
- A per-core hook installed on every core (a device slot) does not change shared policy for cores that don't need it:
  key the policy (idle thresholds, spin lengths) on the capability, not on the slot being present.
- Backpressure ("queue full, retry later") parks the waiter on a list woken by whatever frees room; `wake_by_ref` in
  the same executor pass re-polls the task up to the pass budget.
- Positions, counters and lengths loaded from disk (checkpoint, superblock, record headers) are range-checked before
  any arithmetic on them; property tests cover values near the type's limits instead of narrowing inputs (`>> 1`).
- A multi-step on-disk initialisation (a format over several cores or blocks) is resumable or atomic: a crash between
  its steps must not leave a state that every later boot refuses.
- A fan-out write's error reply does not hide that other cores applied their part: document per-core atomicity (and
  test it), or have every owner admit the write before any applies it.
- A fault-injection or randomized test counts where each fault actually landed (its phase), tells apart phases that
  print the same, anchors on the event itself rather than a log line printed earlier, and asserts that long runs
  covered every phase instead of only logging it.
- A capacity error the caller handles by rotating (freeze, start a new instance) never fires for a request that can't
  fit even an empty instance: that gets its own error, or the caller loops forever.
- Performance numbers taken from the test binary don't include test-only bookkeeping on the measured path (tracking
  tables, refuse switches, atomic counters): gate it off for the measurement, or say in the notes that it's included.
- A test waits for an event with a time bound and a condition, not a fixed number of passes or calls (faster code
  makes pass counts run out first), and each phase of a multi-core handoff publishes into its own slots.
- An on-disk format doesn't depend on a hash or encoding that another crate owns for other purposes unless known-vector
  tests pin it (and the owner's docs say it is now a format).
- A consuming method (`finish(self)`) that can fail for a recoverable reason doesn't destroy the caller's state: take
  `&mut self` or return `self` inside the error.
- A recovery fallback that accepts an older state ("torn, use the previous one") is checked against an independent
  durable witness (e.g. the log has lapped the old checkpoint) before it is accepted; else it is a silent rollback.
  Counters derived from unverified bytes (claimed generations) use checked arithmetic.
- State kept for open readers (pins, epochs, snapshots) is matched to each reader's start, not to "any reader open":
  else a later reader sees what was kept for an earlier one, and nothing drains while readers overlap.
- A log-then-apply write does every fallible step (reservations, allocations) before the append, including the steps
  of other stores it touches; the apply after the append cannot fail.
- Every new "retry later" queue names who wakes it; a batch completion or a flush is not enough on a path that may
  write nothing (a core serving only reads must still drain it).
- A request parked after its arguments were placed keeps its keys' order (a sequencer hold) when the connection keeps
  parsing behind it.
- A new error variant in a host crate: every caller's catch-all arm is checked, since it may now route the variant to
  a fatal path (a core that stops flushing) instead of the recoverable one.
- Space a "may this run" check counts includes pending reclaims, and every reserve covers the largest operation that
  frees space; when the best pick does not fit, the picker falls back to one that does (else compaction and flush
  deadlock).
- A change that grows a kernel struct moved by value (`Engine`, recovery results) is built as every image ci builds
  (debug and release kernel bins, not only the test binary): the 16 KiB frame budget is checked on each.
- A state that refuses or holds input until a task acts (disk full, a stalled flush, a compaction stuck for room):
  the input that can end it (a DEL while full, a new waiter, a freed extent) wakes that task by name, and the flag is
  cleared by every event that changes the verdict, not only by the one that set it (else a lost wakeup leaves the
  core refused for good).
- A wait added to `block_on` or to a `run_on` handler applies only where it is needed (the BSP) and is bounded well
  below `CALL_TIMEOUT`, else a cross-core call times out or two cores wait on each other.
- A shared protocol that names a peer to act (a leader handoff) makes that peer's polling a liveness dependency of
  every core: list what can stop it from polling (a long handler, a stopped core, a capped wait) and test each.
- A hold or job that outlives its request has a named releaser (also when the client is gone or the log failed) and
  reserves its budget before any side effect.
- Fan-out ordering rules (holds in core order) cover every multi-core write, FLUSHALL and the other all-key writes
  included, and hold with the log on and off.
- A message that a hold's owner needs to end the hold (a durability check, an ack) never draws on a budget (credits,
  `PENDING`, job slots) that requests waiting on that hold can use up: it has a reserve of its own, or is one-way.
- A flag that waives a wait condition (a back-pressure override) leaves every place that reads the condition as "work
  is needed" (a fallback cleanup, a full check) seeing the underlying condition, and is bounded to the one step it
  unblocks; else the waiver turns off the recovery it exists for.
- Every parked job has a waker and a terminal error when its log or engine fails (the failure path kicks the retry
  queue, and the first check a retried job meets reports the failure instead of "busy").
- Work run between building an I/O and submitting it never takes resources the submit needs (DMA pages, PRP lists), and
  a multi-page reservation that fails gives back what it took.
- A new `Outcome` or `Reply` variant that carries a loan is handled at every release site (a failed log's
  `without_loan` and `fail_wal`, a fan-out's `take`, an abandoned or dead connection, `retire`, the owner's release
  handler), and those matches are exhaustive: no catch-all arm that would drop the loan.
- A yield meant to let the network or the mesh run crosses a reactor turn (`reactor::next_turn`): a self-waking one is
  polled again in the same turn. Its test counts mesh or device polls, not other tasks' turns.
- A woken task that may take other work than it was woken for passes the wake on while work is left (else that work waits
  beside a parked task that could do it).
- Incremental parsing: the bytes scanned again per arrival are bounded as well as the items parsed again, also for a token
  that never ends (tested with the longest one).
- A commit that makes older log or table data unnecessary waits until the record that justifies it is durable on the
  device, while running and in recovery (reading a record back does not prove that).
- A condition that becomes true by time alone needs a timer as its waker, not only change events; and a baseline
  subtracted from a counter ("already handled") is wrong once the counter also moves with time: key it on identity.
- A field added to a type that crosses modules is silently lost by `..` patterns and shorthand constructors: list every
  such site, or make the patterns exhaustive.
- A value cached per reactor pass (the time) names every path that runs code outside a pass (`block_on`'s root polls,
  `run_on` bodies, boot before the reactor, tests calling in directly): each refreshes it or documents that it may be
  stale, and it is never unset.
- A constant that becomes a live value at several call sites (log on and off, a job, a scan) gets a test per site that
  fails when the constant is put back: a site left behind compiles and passes.
- Kernel code that takes a value from a table names its `expiry` (no `..` on `Found::Value` or `TableState::Value`, no
  `TableState::plain` outside `jobs::Bits`); knowledge kept across awaits ("exists") is checked against the time
  again where it is used.
- A copy or allocation made before a judgment that can make it unnecessary (expired, absent) moves after the judgment,
  on every path (disk, cache, MGET).
- A test that asserts "nothing was dropped (or committed)" also asserts that the operation ran to its end: an
  abandoned compaction or flush drops nothing either.
- A design names the call chain that reaches each check; a check that only a test hook can reach is marked as a
  defence, in the design and in its comment.
- A test that steers a policy branch through geometry (room, reserve, target size) takes the thresholds from the code,
  not from a formula derived again, and asserts which branch ran.
- Two borrows that assert on re-entry and nest (the LSM state, the store) have one order, written at both helpers.
- A timer deadline derived from stored or user data (an expiry) is capped, and the arming code saturates instead of
  wrapping.
- A baseline kept by identity ("already handled") states what a merge of handled and unhandled items becomes, and is
  tested for counting too much and for hiding what is left; a bound that replaces a count is checked against what
  the passes it starts actually free.
- "Older than" derived from ids taken at an operation's begin is not commit order when two tasks interleave: use
  identity, or prove the allocations serial.
- A resume token taken at an abandon describes the state then; what the resumed operation claims at its end is
  bounded by the snapshot of its first begin.
- A timer for a wall-clock time is held and compared by its monotonic deadline, not by the wall-clock value.
- A self-wake meant for "the next pass" uses `reactor::next_turn`: `wake_by_ref` is polled again in the same pass, with
  the same cached time.
- A test-only mirror of a task's state ("armed for X") is written from the state itself, after the operation, not from
  the value the code intends: else an assert on its absence passes with the resource leaked.
