# 0011: One device flush shared by the cores' logs

- Status: accepted
- Date: 2026-12-26

## Context

Each core has its own write-ahead log (ADR 0002) on its own NVMe queue pair (ADR 0005). A batch is durable after
its write commands complete and then a device flush completes. Roadmap 7.5a measured `bench --wal on`: a batch's
write takes 0.26-0.5 ms and its flush 2.5-10.4 ms. QEMU runs one host `fdatasync` at a time, and it merges two
flushes only when no write completed between them. So the four cores' flushes queue up: a flush takes about 2.6 ms
times the cores flushing at once, and the VM completes about 357 flushes per second, each making one core's batch
durable. Durable SETs run at 0.27-0.52x Redis with `appendfsync always` once writes overlap (Redis does one fsync per
event-loop pass for all its clients).

The NVMe base specification (Flush command) states: "The flush applies to all commands completed prior to the
submission of the Flush command" for the namespace. It names no submission queue, so a flush on core A's queue
covers core B's writes whose completion B saw before A submitted the flush. QEMU ignores FUA on writes, so FUA is no
alternative.

## Options

1. One flush per core per batch (today). Simple; the cores' flushes serialize on the device.
2. A shared flush: a core whose batch writes completed joins the next flush any core submits. One flush makes every
   joined core's batch durable. Needs one small piece of state shared by all cores.
3. A longer commit window per core (wait before sealing). More records per flush, but still one flush per core, so
   the serialization stays, and latency at low load rises.
4. One core does all flushes for the others. A fixed leader adds a cross-core round trip even when only one core
   writes.

## Decision

Option 2, as a flush group shared by every core, in a no_std host crate with a loom model (`crates/flushgroup`):

- State: one cache-line-padded word set: the sequence number of the last flush submitted, of the last one completed,
  whether one is in flight, and a per-core waiter slot (target sequence and waker).
- A core whose batch writes completed joins: it registers for the first flush submitted after its join (a
  read-modify-write on the shared word, so the order "my writes completed, then that flush was submitted" holds).
  With no flush in flight it becomes the leader: it submits the flush on its own queue. With one in flight it waits.
  The flush in flight may have been submitted before its writes completed, so it does not count.
- When the leader's flush completes, it records the completed sequence, wakes every core whose target it reached
  (remote wakes through the executor's inbox), and when cores are waiting for the next one it submits that flush
  right away. A core needs at most two flush times, and one flush carries every core that joined.
- A flush error is reported to every core waiting for it. Each fails its log as today: a failed write or flush stops
  that core's acknowledgements.
- Every device flush of the kernel goes through the group (log batches, table and manifest writes, superblocks), so
  no flush outside the group interleaves.
- A controller without a volatile write cache needs no flush, as today.
- Amended 2026-12-26: when a flush completes and cores joined meanwhile, the completing leader submits nothing itself;
  in the same atomic step it names one of the waiting cores leader of the next flush. Otherwise a leader's own log
  would wait behind the other cores' flushes. Costs: one remote wake per handoff, which may end an idle sleep, and a
  waiting core that stops polling (a long call handler, a stopped core) now delays every core rather than only
  itself. The BSP's `block_on` holds until its joined flushes finish (at most 2 s, half the call timeout).

The durability rule does not change. A reply leaves only once a flush submitted after its record's write completed has
completed. Recovery does not change.

## Consequences

- An exception to ADR 0005's shared-nothing: one shared cache line, touched once per batch per core (hundreds per
  second, not per request). The request path stays shared-nothing.
- Expected from 7.5a's numbers: a commit at 12 clients goes from about 10 ms to about 3-5 ms, and each host fsync
  carries about 4 times the records.
- New lock-free code: loom and miri in ci for `crates/flushgroup`, and a model of the ordering argument above.
- A core that stops (a test's restart) must not be left as leader. Its flush completes or fails before it leaves.
