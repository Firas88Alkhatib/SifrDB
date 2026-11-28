# SifrDB architecture

> Living document. Only describe what has been **decided** (see [decisions/](decisions/)). Mark everything else as
> *open*.

## Overview

SifrDB is a single bootable image: kernel and database in one address space, running in a VM. There is no userspace
and there are no syscalls.

```
+-------------------------------------------------------------+
|                      SifrDB image (ring 0)                    |
|                                                             |
|   query / wire protocol    <- open                          |
|   storage engine           <- open                          |
|   per-core workers         <- open                          |
|   memory management        <- open                          |
|   drivers (net, block)     <- open                          |
|   boot / arch (x86_64)     <- open                          |
+-------------------------------------------------------------+
|                 VM (QEMU/KVM, UEFI via OVMF)                 |
+-------------------------------------------------------------+
```

## Layers

### Boot and arch
*Open.* Target: `x86_64-unknown-none`.

### Memory
*Open.*

### Concurrency / SMP
*Open.* Goal: one shared-nothing worker per core.

### Drivers
*Open.* Goal: direct NIC and disk access, with no filesystem.

### Storage engine
*Open.*

### Network and protocol
*Open.*

## Decisions index

| ADR | Title | Status |
|-----|-------|--------|
| —   | none yet | — |
