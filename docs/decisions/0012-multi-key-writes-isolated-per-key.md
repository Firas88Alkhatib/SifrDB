# 0012: Multi-key writes are isolated against single-key commands

- Status: accepted
- Date: 2026-12-29

## Context

Each core owns the keys that hash to it (ADR 0005). A command over keys of several cores (multi-key DEL today; MSET
and MSETNX in roadmap 8.1) runs as one part per owner core. Each part is applied and logged on its own core, so the
command is atomic per core only:
- a client can see part of it: GET a sees the new value, then GET b on another core still sees the old one;
- after a crash, part of it may survive, since each core has its own log (ADR 0002);
- if one core refuses its part (disk full, a WAL error), the others' parts stay applied.

Redis runs every command alone (one thread), so its MSET is all-or-nothing for every reader. With AOF it is also
atomic across a crash.

## Options

1. Per core, as today: no extra cost, and every reader may see part of a multi-key write.
2. Isolated against single-key commands: every single-key command sees a multi-key write whole or not at all.
   Multi-key reads (MGET, EXISTS) still read each core on its own, so they may straddle one.
3. Full isolation: multi-key reads also hold their keys, in core order (one round trip per core touched for every
   multi-core MGET), or in parallel with wait-die deadlock handling (more lock-free code).
4. Option 3 plus crash atomicity: a prepare and a commit record on every core's log (two-phase commit).

## Decision

Option 2 (the author's choice), amended after the design check (same day):

- **The walk.** A multi-key write (MSET, MSETNX, multi-key DEL) visits its owner cores one after another, in
  ascending core order (the requester's own core in its place). On each core it is admitted through that core's
  `kvstore::seq::Sequencer`, so it waits for earlier commands on its keys. Then it applies and logs its part, and
  keeps its keys held. It moves to the next core without waiting for its part to be durable. MSETNX walks twice: the
  first pass holds the keys and checks that none exists, and the second applies, as the jobs that already hold them.
- **The release.** Once every part has been applied and is durable, the requester sends each owner a one-way release,
  and the holds end. A command on a held key waits in the sequencer until then.
- **Everywhere.** The sequencer, its jobs and the holds exist whether the log is on or off.
- **FLUSHALL** walks the cores in the same ascending order, holding each core's barrier until its release.
- **Budget.** A hold reserves its job and sequencer slot before its part changes anything (`Busy` until then). Holds
  have their own budget, at least the connections that can each have one write in flight, so they never take the
  jobs reads need. A part tracks all its keys' hashes, so it is not a barrier merely because it holds more than four
  keys.

Why this is enough for single-key commands. On each core the holds cover the time from the write's part being applied
until the write is applied and durable everywhere. A single-key command that reaches a core before the write's part
sees the old value. Any command on that key that runs later sees the whole write. A client that reads key b (old),
then key a (new) saw the write happen between its two reads. A client that reads a (new) and then b also sees b new:
a was released only after b had been applied. Since the release waits for every part to be durable, no reader sees a
write that a crash could take back in part.

Deadlock. Every multi-key write and FLUSHALL takes its holds in the same global order (ascending core id), and holds on
one core are granted in arrival order, so no cycle can form. The design check went through this: the highest core's
holds always drain, since they need nothing more, and by induction every lower core's do too. That covers barriers,
`Full`, parked writes, flushes and stalled requests. Holds taken in parallel could deadlock: two writes would each
hold one core and wait for the other.

What is not covered:
- A multi-key read (MGET, EXISTS over several cores) reads each core on its own and may straddle a multi-key write.
- A crash may keep the parts of a write on any subset of its cores (each core's log is durable on its own). No reader
  saw such a write before the crash.
- A refused part (disk full, WAL error) holds nothing and ends the walk. The parts already applied stay in place, and
  the client gets the error. For MSETNX, a refusal in its apply pass can leave it partly applied.

Full isolation of multi-key reads, and crash atomicity, are for the cross-core transaction task that MULTI/EXEC will
need.

## Consequences

- A multi-key write over k cores costs k cross-core round trips one after another, plus one wait for durability (one
  shared flush, ADR 0011, rather than k), plus a one-way release per core.
- While any hold exists, each command on that core looks up its keys in the sequencer (with no hold it skips the
  lookup, as today). A command on a held key waits up to the write's walk plus its flush.
- An owner core keeps a hold after it answers a part: a new job state, freed only by the release or when the owner's
  log fails. There is also a new one-way message kind. A requester whose client is gone still sends every release,
  retried while the ring is full.
- Multi-key DEL moves to this scheme too. Its parts were in parallel and now run in order: slower over several cores.
- The difference from Redis is documented in the compatibility notes: multi-key reads may straddle a write, and crash
  atomicity is per core.
