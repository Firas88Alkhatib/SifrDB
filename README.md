# SifrDB

**A database that owns the whole machine.**

SifrDB is an experimental database unikernel written in Rust. The database does not run *on* an operating system, it *is* the operating system: a single bootable image with no userspace and no system calls, running directly in a virtual machine.

> **Status:** early development. Not production-ready.

## Why

In the cloud, a database usually runs in a VM whose only job is to run that one database. Yet it still pays for a general-purpose OS built to protect many untrusted programs from each other: system calls, page-table switches, TLB and cache pollution, double caching through the page cache, and a generic I/O stack.

When the VM is already the isolation boundary, most of that is redundant. SifrDB removes it and lets the database control the hardware directly:

- **One address space:** no context switches and no page-table switches.
- **Direct I/O:** the database talks to the network and disk devices itself, with no filesystem in between.
- **Full control of memory:** huge pages and memory layout chosen by the database.
- **One worker per core:** shared-nothing, with no locks on the hot path.

## Running

### Requirements

- Rust
- QEMU
- A KVM-enabled environment (falls back to slow TCG without `/dev/kvm`)
- Network access on the first run (OVMF firmware is downloaded once into `target/ovmf`)

### Run

```bash
cargo xtask run        # boots headless; serial output on the terminal, Ctrl-A X quits
```

## Contributing

Contributions, bug reports and discussions are welcome.

## License

MIT. See [LICENSE](LICENSE).