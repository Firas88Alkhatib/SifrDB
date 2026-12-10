# 0002: Storage: per-core WAL with group commit + LSM tree

- Status: accepted
- Date: 2026-12-10

## Context

Writes must be durable across a crash or power loss, the engine must fit the per-core shared-nothing design (ADR 0005),
and Phase 2 (SQL) needs ordered keys.

## Options

1. LSM tree: sequential writes, good write throughput, ordered keys, natural per-core sharding.
2. B+tree with a buffer pool: good range reads, but random writes and more complex crash recovery.
3. Log-structured hash (Bitcask): simplest, but every key must fit in RAM and range scans aren't supported.

## Decision

Each core owns a WAL (CRC32C-checksummed records with LSNs and group commit) and an LSM tree: a skiplist memtable,
SSTables with bloom filters and a block index, a manifest, and leveled compaction with a block cache. A write is
acknowledged only after its WAL record is durable on disk.

## Consequences

- The formats live in host-testable no_std crates (`crates/wal`, `crates/lsm`), tested with proptest against a
  `BTreeMap` model and fuzzed.
- Each core's WAL and SSTables live in its own LBA range on the NVMe namespace (no filesystem).
- Crash/restart E2E tests are needed (roadmap 6.3).
