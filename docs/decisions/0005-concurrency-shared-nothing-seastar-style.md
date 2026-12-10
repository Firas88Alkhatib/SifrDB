# 0005: Concurrency: Seastar-style shared-nothing

- Status: accepted
- Date: 2026-12-10

## Context

The design goal is one worker per core with no locks on the hot path.

## Options

1. Seastar-style: each core owns a key shard and its own engine, WAL and device queues; cross-core requests travel
   over SPSC message rings.
2. Connections pinned to cores with shared storage behind locks or atomics: simpler, but breaks the no-locks goal.

## Decision

Each core owns a hash range of the keyspace and its own memtable, LSM, WAL, NVMe queue pair and NIC queue pair. A core
that receives a request for a key it does not own forwards it to the owning core over a lock-free, cache-line-padded
SPSC ring (one ring for every ordered pair of cores), and the reply returns the same way. Each core runs a polling
reactor with a minimal async executor that does not allocate on the hot path.

## Consequences

- Needs SMP bring-up (M1), `crates/ring` (M2) and `crates/shard` for key-hash routing.
- Multi-key commands (MGET/MSET) fan out to several cores and gather the replies.
