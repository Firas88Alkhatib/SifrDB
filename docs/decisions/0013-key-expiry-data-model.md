# 0013: Key expiry: data model, formats and clock

- Status: accepted
- Date: 2026-12-30

Extends [ADR 0010](0010-lsm-data-model-and-range-layout.md) (LSM data model). Commands and the background sweep are
roadmap 8.3 and 8.4; this decides what is stored, when an expired entry may be dropped, and where the time comes from.

## Context

Redis keys can carry a time to live. It must survive restarts, hold for keys that live only in tables, and cost nothing
for keys without one. Log records may be *relative*: an APPEND finds its base in the tables at replay, so whatever
drops expired entries from the tables must not remove a base that a replay still needs.

## Decision

**Expiry is an absolute time**: `u64` milliseconds since the Unix epoch, 0 = none. A key is expired when
`now >= expiry`. An expired value reads as absent everywhere (like a tombstone: it still hides older copies). Replay
never evaluates an expiry; it only restores it.

**One clock per core.** Commands and the drop rule below use the same per-core cached time, read once per reactor pass
and never going back while running. A command judges expiry once, when it executes, not when it arrived: its table read
may have taken a while.

**In memory** it lives in the value's header: `refs`, `len` and `cap` become `u32` (a store's cap keeps values far below
4 GiB), which makes room for the expiry in the same 24 bytes. `Entry` stays 32 bytes. A key without expiry costs one
compare on a cache line the read touches anyway. Every path that copies or reallocates a value carries its expiry over;
changing the expiry of a frozen store's value copies it into the active store.

**Log records** (new tags; the existing ones keep their layout and mean "no expiry", except APPEND, which keeps the
base's):

| record | bytes after the tag | written by |
|---|---|---|
| `SetEx` (6) | expiry `u64`, key length `u32`, key, value | SET with a TTL; INCR's result on a key with one |
| `Expire` (7) | expiry `u64` (0 = remove), key length `u32`, key | EXPIRE family, PERSIST, GETEX |

- `Expire` does not carry the value (it can be 8 MiB); replay takes it from the tables as for APPEND. With no base (a
  FLUSHALL later in the log already removed the tables) it does nothing.
- A write to an expired key logs an absolute record (`Set`), never an `Append`: replay would append to the dead value.
- An expiry already past is logged as a `Del`. Removing an expired key from memory (8.3, 8.4) logs a `Del` too: else a
  later `Append` would replay onto the dead value.

**Tables** (format version 2): the entry tag becomes 0 for a tombstone, else `((len << 1) | has_expiry) + 1`; with
`has_expiry` the 8 expiry bytes (never 0) follow the key; the size bounds of flush and compaction count
them. The footer and the manifest's add-table edit gain the number of entries with an expiry and their smallest and
largest expiry, so 8.4 can pick tables worth compacting without another format change.

**Dropping.** A flush or compaction turns an expired value into a tombstone; the existing rule then drops the tombstone
when nothing below may hold the key. It may do so only if, at that moment on the core that owns the key:

1. the value is expired by the core's clock;
2. no memtable has an entry for the key (for a flush: none newer than the store being flushed); and
3. no FLUSHALL is waiting for its table removal to be durable.

Why this is safe: a relative record still in the log (`Append`, `Expire`) saw its base alive and left an entry in a
memtable that is not yet in a durable table, so (2) keeps the base; only FLUSHALL removes such entries early, hence (3).
Any later write judges the key by the same clock, finds it expired and logs an absolute record. After a boot the
replayed records are in the memtable again, so the rule needs nothing persisted. It costs one hash lookup per expired
entry.

**Clock.** Wall time = a wall-clock reading at boot + the monotonic clock since, so it never goes back while running.
The reading comes from KVM's wall clock (`MSR_KVM_WALL_CLOCK_NEW` with the kvmclock system time) when the hypervisor
offers it, else from the CMOS RTC (whole seconds, UTC). No NTP: drift is that of the TSC calibration, measured and
noted.

**Old images are refused** (superblock version 3), as with version 2: there are only development images.

## Rejected

- Logging the whole value with every EXPIRE/PERSIST: simple, and nothing is relative, but up to 8 MiB of log for a TTL
  change, and refreshing a TTL is common (sessions).
- Dropping whatever is expired: PERSIST on a key whose old copy is in a table, the old expiry passes, compaction drops
  that copy, a crash before the flush: replay finds no value and an acknowledged key is lost.
- A time horizon instead of rule (2) (drop what expired before the oldest unflushed memtable began): safe too, but it
  stands still on an idle core, after a boot and while the disk is full.
- A separate index of expiries per core: memory for every key with a TTL, also those only on disk (against ADR 0010).
- Reading version 1 tables too: code and tests for images nobody has.

## Consequences

- EXPIRE on a key that lives only in tables reads it and puts the whole value into the memtable, as APPEND does.
- Space of expired keys comes back at compaction only. Cleanup's worth counts expired entries like tombstones; a bottom
  level that holds only expired keys, with nothing above it, waits for 8.4's sweep.
- DBSIZE may count expired keys that are still in memory (Redis does too); KEYS and scans of tables skip them.
- If the host's clock is set back between boots, keys live longer by that much, and one already seen as expired can come
  back (as in Redis).
- Values of 63 to 126 bytes take one more byte per table entry (the tag's varint).
