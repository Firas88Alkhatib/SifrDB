# 0001: Product: Redis-compatible KV first, relational SQL later

- Status: accepted
- Date: 2026-12-10

## Context

SifrDB needs a first product that proves the unikernel design end to end and can be benchmarked against a well-known
baseline, while leaving room for the long-term goal of a full relational database.

## Options

1. Redis RESP key-value: small parser, trivially sharded by key hash, existing clients and benchmark tools.
2. Custom binary KV protocol: fastest to parse, but needs our own client and benchmark tools.
3. Relational over the PostgreSQL wire protocol: the long-term goal, but needs a planner, catalog and types up front.

## Decision

Phase 1 is Redis-compatible (RESP2 and RESP3) with the core string commands: PING, ECHO, GET, SET (EX/PX/NX/XX), DEL,
EXISTS, INCR/DECR, MGET/MSET, EXPIRE/TTL, HELLO, plus COMMAND/INFO stubs. Phase 2 adds a relational SQL layer.

## Consequences

- redis-cli, redis-benchmark and memtier_benchmark can drive end-to-end and performance tests.
- The storage engine keeps keys **ordered** (LSM, ADR 0002) so that range scans needed by SQL are possible later.
- More Redis data types (hash, list, set) are deferred to after M9.
