# 0004: Network stack: smoltcp per core

- Status: accepted
- Date: 2026-12-10

## Context

RESP runs over TCP. Writing our own TCP/IP stack first would delay every end-to-end milestone.

## Options

1. smoltcp: a proven no_std TCP/IP crate.
2. Our own zero-copy TCP/IP stack: maximum control, but a large and bug-prone amount of work up front.

## Decision

Use smoltcp, one independent interface and socket set per core, driven by a smoltcp `Device` adapter over that
core's virtio-net queue pair.

## Consequences

- Fast route to a working RESP server.
- If profiling (M9) shows smoltcp is the bottleneck, replace it with our own stack in a new ADR.
