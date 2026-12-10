# 0007: Performance target: beat Redis on the same VM shape

- Status: accepted
- Date: 2026-12-10

## Context

"Very optimized" needs a measurable target.

## Decision

Compare SifrDB with Redis running in a Linux guest that has the same vCPU count and RAM, using redis-benchmark and
memtier_benchmark. Track throughput and p50/p99 latency in `bench/baseline.json`. Tasks that touch the hot path are
benchmarked, and regressions are flagged before the commit.

## Consequences

- Needs a reproducible benchmark setup (roadmap 4.6) and a host network setup that doesn't dominate the results.
- Hot-path rules: no allocation, no locks, no false sharing, batch where possible, huge pages for large regions.
