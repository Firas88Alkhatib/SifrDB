# 0010: LSM data model and the layout of a core's range

- Status: accepted
- Date: 2026-12-24

Refines [ADR 0002](0002-storage-per-core-wal-and-lsm.md) (per-core WAL + LSM), which stays accepted.

## Context

Until roadmap 7.3 every key lives in RAM in the per-core hash store (`crates/kv`), and the write-ahead log only makes
writes durable: a full log refuses writes, and the dataset can never exceed memory. ADR 0002 decided on an LSM tree
but left two things open: what memory holds, and where the log, the manifest and the tables live inside a core's LBA
range (CLAUDE.md's "Still open"; the equal 1 MiB-aligned ranges per core are recorded in docs/history.md 5.2).

## Options

1. Memory as the full dataset, tables only as a faster restart (a checkpoint of the hash store): simple reads, but
   the dataset stays bounded by RAM.
2. A true LSM: memory holds only recent writes, older data lives in SSTables on the disk, reads that miss memory read
   the tables. The dataset may exceed RAM.

For the memtable: the skiplist of `crates/memtable` (ordered, so a flush needs no sort), or the hash store
`crates/kv` already has (memory cap, values lent across cores, ~35x faster point lookups), sorted when frozen.

For the range: a filesystem, or fixed regions computed from the range's size.

## Decision

**True LSM** (option 2; author, 2026-12-24). Memory holds the active memtable and, while a flush runs, the frozen one
before it. A flush turns the frozen memtable into an SSTable and moves the log's checkpoint past its records; the log
then reuses their sectors. A GET looks in the memtables, then in the tables newest first (asynchronously in the
kernel). Compaction (roadmap 7.4) bounds the number of tables.

**The memtable is `crates/kv`'s hash store**, sorted when frozen (a bounded-step merge sort, so the core keeps serving
while it sorts); `crates/memtable` stays for ordered scans later.

**The range layout** (`wal::superblock::layout`, superblock version 2), every part starting on a MiB boundary, sizes
from the range's size `R` in whole MiB:

| part | size | at 256 MiB (test image) | at 1 TiB |
|---|---|---|---|
| header | 1 MiB: the superblock in its first page | 1 MiB | 1 MiB |
| manifest | `clamp(R / 1024, 1 MiB, 64 MiB)`, two halves | 1 MiB | 64 MiB |
| write-ahead log | `clamp(R / 4, 4 MiB, 2 GiB)`, circular, 4 KiB sectors | 64 MiB | 2 GiB |
| tables | the rest in whole pages, at least 4 MiB | 190 MiB | ~1022 GiB |

- The log only holds what is not yet in tables (active memtable, frozen memtable, the slack a flush needs), so it
  does not grow with the range past 2 GiB; recovery replays at most that much. The kernel sizes its memtable cap
  from the log (7.3b: at most a third of it, so a flush always has room to finish).
- The manifest is two halves, each a log in the WAL's sector format (CRC32C chained, a batch lands whole or not at
  all) of edit records: add table, remove table, checkpoint, next table id, after a snapshot of the whole state. A
  commit is one batch; when it does not fit, the state with the commit applied is written as a snapshot of the next
  generation into the other half. Recovery keeps the valid half of the highest generation. Each half's log id is
  derived from the superblock's log id and its generation, so stale sectors never pass as current ones.
- Tables live in extents of whole 4 KiB pages of the table area, allocated best fit and rebuilt from the manifest at
  recovery (never written to disk). An extent is reused only once the commit removing its table is durable and no
  read still holds the table.
- No filesystem: the regions are fixed per range and recorded in the superblock; a superblock of version 1 (the whole
  range after the header as the log) is refused: those images were dev-only.

## Consequences

- The dataset may exceed RAM; a GET that misses memory costs a table read per table that may hold the key (bloom
  filters keep that near one), until the block cache (7.4).
- Writes no longer fail when the log is full: the writer reports back-pressure (`NeedsFlush`) and a flush frees the
  space; only a table area with no room for a flush is an error (compaction, 7.4, reclaims space).
- The logic is host-testable in `crates/lsm` (no I/O: step machines that hand out writes, flushes and reads),
  crash-tested over a simulated disk with a volatile write cache; the kernel integration is roadmap 7.3b.
- Recovery reads the manifest, opens every live table (footer checked against the manifest, index and filter kept in
  memory), then replays the log from the checkpoint (`lsm::recover`, then `lsm::replay`). A half claiming the valid
  half's generation or above is refused unless it reads as a torn snapshot; and since damage to a half's first page
  can hide its claim, the half chosen is checked against the log: a later lap's sector in its checkpoint's slot means
  a newer half was lost, and recovery refuses rather than replay from an older checkpoint and drop acknowledged
  writes.
- Records relative to an older value (APPEND, INCRBY) replayed after a checkpoint must find their base: in the
  memtable when an earlier replayed record wrote it, else in the tables (`replay` hands each record a resolver that
  reads them), or they must be logged as absolute results. The plan for 7.3b, not a decision yet: INCR/INCRBY log
  the resulting integer, APPEND resolves its base through the tables at replay.
- Damage to the newest commit of a manifest half reads as a torn write and is dropped (as in the log); a durable
  pointer to the ends would tell the two apart.
