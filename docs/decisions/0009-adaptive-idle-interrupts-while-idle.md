# 0009: Adaptive idle: device interrupts only while a core is idle

- Status: accepted (amends [0003](0003-devices-nvme-and-virtio-net-polled.md): devices stay polled on the hot path)
- Date: 2026-12-16

## Context

ADR 0003 has every core busy-poll its device queues and accepts that "polling cores run at 100%". Roadmap 4.3b
measured what that costs once every core owns a virtio-net queue pair (docs/history.md, 4.3b): over a tap with vhost,
four spinning vCPUs plus four vhost threads ran at 100 % and PING with 12 clients and pipeline 16 fell from 763k req/s
(one serving core) to 548k; two serving cores reached 900k. The loss starts with the third spinning vCPU and is worst
under nested KVM (WSL2), where every exit and every spinning host thread is expensive. A halt with a short LAPIC nap
does not help: KVM's `halt_poll_ns` (200 µs) keeps the host thread spinning, and connections that land on a napping
core wait for the nap. The core has to sleep until the device itself says there is work.

## Options

1. Keep 100 % polling (0003 as is): lowest wake latency on an idle core, but cores compete with each other and with the
   host's vhost threads for CPU; it measured slower than one core.
2. Serve on fewer cores: helps on this host, wastes cores and does not scale with load.
3. Adaptive idle, NAPI-style: a core polls while it has work and for a short spin after the last work; then it
   enables its RX queue's MSI-X interrupt (targeted at that core), re-checks the queue, and halts until the interrupt,
   a mesh doorbell or a timer. On wake it suppresses the device interrupt again and polls.
4. Fully interrupt-driven I/O: the worst tail latency under load (an interrupt per batch), against ADR 0003's intent.

## Decision

Option 3. Under load nothing changes: queues are polled and device interrupts stay suppressed
(`VIRTQ_AVAIL_F_NO_INTERRUPT`, later NVMe's interrupt mask); there is no interrupt on the hot path. A core with nothing
to do for the idle spin (a constant, tuned by benchmark) arms its device interrupt and sleeps through the reactor's
existing announce / re-check / `sti; hlt` handshake, which must also re-check the device queue after arming, so no
work is lost between the last poll and the halt. The interrupt handler only acknowledges (EOI); the woken reactor
polls. NVMe (M5) follows the same rule.

## Consequences

- Needs MSI-X: the table in a BAR, one vector per queue pair aimed at the owning core's LAPIC, a shared IDT vector,
  and the virtio `queue_msix_vector` / `config_msix_vector` setup (today config MSI-X is disabled).
- New race to test: a frame that arrives between the last poll and the halt must wake the core (lost-wake tests,
  repeated, KVM and TCG).
- Wake latency for the first packet after an idle period rises by one interrupt delivery; p99 under load should not
  change. The idle spin trades CPU for that latency.
- Idle cores no longer burn host CPU, which matters for the benchmark (and the Redis comparison, ADR 0007) on a shared
  host.
