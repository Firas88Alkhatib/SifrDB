//! virtio-net (roadmap 4.1, 4.3b, 4.3c; ADRs 0003, 0009): a polled driver for the modern virtio-pci network device
//! (QEMU `virtio-net-pci,disable-legacy=on`, 1af4:1041) with one receive and one transmit queue per queue pair, one
//! pair per serving core, raw Ethernet frames, and a receive interrupt only while the owner core sleeps. The device
//! logic (init steps, split rings, the control queue, header and length rules) is `crates/virtio` (`virtio_core`);
//! this module maps the device's structures, provides the DMA memory and moves frames in `DmaBuf`s without copying.
//!
//! # Use
//!
//! [`init`] (one pair) or [`init_multi`] (up to the given number of pairs; lazily, on the core that will poll pair 0:
//! boot does not wait for it) claims the first virtio-net function, runs the virtio 1.2 3.1.1 sequence (reset,
//! ACKNOWLEDGE, DRIVER, features `VERSION_1 | MAC (| STATUS)`, plus `CTRL_VQ | MQ` if more than one pair is wanted
//! and both are offered, FEATURES_OK, MSI-X on with every entry masked, the queues of every pair (receiveqN = 2(N−1)
//! with MSI-X entry N−1, transmitqN = 2(N−1)+1 without) and the control queue (2 · `max_virtqueue_pairs`, without),
//! bus mastering, pair 0's receive buffers posted,
//! DRIVER_OK), then with several pairs the control command `MQ_VQ_PAIRS_SET` (5.1.6.5.5; polled for its ack, bounded;
//! a refusal leaves one pair active; no answer or a broken control queue resets the device and brings it up again with
//! one pair and no control queue), and returns the only [`VirtioNet`]; a second `init` while it lives is
//! `AlreadyClaimed`. Dropping it resets the device and frees everything (or, if the reset does not complete, leaks the
//! memory the device may still write).
//!
//! The pairs live in the `VirtioNet` until a core takes one ([`VirtioNet::take_pair`]) and gives it back
//! ([`VirtioNet::return_pair`]); pair 0 stays with the device ([`VirtioNet::queues`]) unless taken too. A pair not
//! returned when the device is dropped keeps working on a reset device (it receives nothing, its sends are never
//! completed) and leaks its rings and buffers when it is dropped itself: no memory the device was given is freed
//! while the device may still use it. Pairs other than 0 get their first receive buffers from their owner core's
//! pool, at its first receive (the queue is empty until then; the device holds or drops what arrives for it).
//!
//! The hot path is [`QueuePair`] (`&mut self`, `Send`, not `Sync`: one core owns it):
//!
//! - Receive: [`QueuePair::receive`] / [`receive_batch`](QueuePair::receive_batch) hand out [`RxFrame`]s, each owning
//!   the `DmaBuf` the device wrote (frame at offset 12, after the virtio-net header). Dropping a frame returns its
//!   buffer to the pool of the core that allocated it (lock-free from any core); the queue is refilled from this
//!   core's pool in batches (a quarter of the ring, or whenever a poll finds nothing new), one publish and at most one
//!   notification per refill. A frame can be handed to another core without a copy ([`RxFrame::into_raw`] /
//!   [`RxFrame::from_raw`]: receive steering, `net::forward`).
//! - Transmit: [`TxFrame::new`] takes a `DmaBuf` and zeroes the header; the caller writes the frame in place;
//!   [`QueuePair::send`] pads runts to 60 bytes and posts the buffer (lent to the device until it is done); one
//!   [`QueuePair::flush`] publishes the batch with one index store, notifies the device if it asks for it, and returns
//!   completed buffers to the pool.
//!
//! No allocation beyond the per-core DMA pools, no locks, no copies. Queues are polled: `avail.flags` asks the device
//! for no interrupts.
//!
//! # Interrupts while idle (ADR 0009)
//!
//! Init enables MSI-X (every entry masked) before the queues are set up and gives receive queue N table entry N
//! (`queue_msix_vector`); transmit queues, the control queue and configuration changes get `NO_VECTOR`. A pair whose
//! vector the device did not take (past its table, or no MSI-X) stays polled only. The owner core's reactor, about to
//! sleep, calls [`QueuePair::arm_rx_interrupt`]: the entry is aimed at that core's LAPIC (`DEVICE_VECTOR`, physical,
//! fixed, edge; masked while it changes) the first time and whenever the pair moved, `NO_INTERRUPT` is cleared and a
//! full fence follows; then [`QueuePair::rx_pending`] re-checks the used ring. After the sleep
//! [`QueuePair::disarm_rx_interrupt`] sets `NO_INTERRUPT` again. Dropping the device disables MSI-X (entries masked)
//! after the reset. A pair still out when its device is dropped keeps its entry handle; it aims only at its own
//! table, which the next `init` masks and re-enables.
//!
//! # DMA contract (`dma` module docs)
//!
//! Rings live in one zeroed `DmaRegion` per queue, reached only through the raw pointers inside `SplitQueue` /
//! `CtrlQueue` (atomic indices, volatile entries; no `view`/`as_bytes` borrow while the device is live); the control
//! command and its ack byte live in the control queue's region after its rings, reached through raw pointers too.
//! Receive buffers are lent with `DmaBuf::into_raw` and rebuilt with `from_raw` once their used entry was validated
//! (id in range and outstanding, length within the buffer), so no CPU reference exists while the device writes them.
//! Transmit buffers are lent too (the device only reads them), so the caller cannot free one under the device. Bus
//! mastering is cleared at the start of `init` and enabled only once every queue exists and the MAC checked out;
//! memory given to the device is freed after a reset the device confirmed (then bus mastering is cleared again), or
//! at once if bus mastering was never on; otherwise it is leaked.
//!
//! A device that breaks the ring protocol (bad id, double completion, index overrun) makes the queue pair return
//! [`NetError::Device`] once and [`NetError::Broken`] afterwards: the caller drops the device (reset) and may `init`
//! again.

use alloc::vec::Vec;
use core::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use pci_crate::{VIRTIO_VENDOR_ID, VirtioCap, virtio_cfg};
use virtio_core::{
    ctrl::CtrlQueue,
    net::{self, MAX_FRAME, MIN_FRAME, NET_HDR_LEN, REQUIRED_FEATURES, ctrl, net_feature},
    queue::{Direction, RING_ALIGN, RingLayout, SplitQueue, UsedError},
    status,
    transport::{self, CommonCfg, InitError, NO_VECTOR, QueueAddrs},
};

use crate::{
    cpu::{apic_id_of, get_cpu_id, idt::DEVICE_VECTOR},
    dma::{self, BufId, DmaBuf, DmaError, DmaRegion, RegionAlign, SizeClass},
    pci::{self, BarError, Mmio, MsixEntry, MsixTable, Reg},
    time::{self, Duration},
};

#[cfg(test)]
mod tests;
/// Test hook (`net`'s device-fault tests): see `tests::inject_tx_used_overrun`.
#[cfg(test)]
pub(crate) use tests::inject_tx_used_overrun;
/// Test hook (`net::echo`'s start tests): see `tests::release_stale_pair_buffers`.
#[cfg(test)]
pub(crate) use tests::release_stale_pair_buffers;

/// PCI device ID of a modern (virtio 1.x only) network device: 0x1040 + device type 1.
pub const VIRTIO_NET_DEVICE_ID: u16 = 0x1041;

/// Entries per queue we ask for (capped by the device's maximum; QEMU's is 256). Each posted receive buffer is a
/// 2 KiB `Packet` buffer, so a full receive ring holds 512 KiB of this core's pool.
pub const QUEUE_SIZE: u16 = 256;

/// How long a reset may take before the device is given up (QEMU resets synchronously).
const RESET_TIMEOUT: Duration = Duration::from_millis(100);

/// Entries of the control queue we ask for: one command is in flight at a time (two descriptors).
pub const CTRL_QUEUE_SIZE: u16 = 16;
/// How long the device may take to answer a control command (QEMU answers in the notification's exit; generous for
/// TCG). Without an answer by then, one queue pair stays active.
const CTRL_TIMEOUT: Duration = Duration::from_secs(1);
/// Most queue pairs a driver instance sets up (the device may offer up to 0x8000).
pub const MAX_PAIRS: u16 = crate::cpu::smp::call::MAX_CPUS as u16;

/// Why the driver failed or refused an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetError {
    /// `init`: no virtio-net function was enumerated.
    NoDevice,
    /// `init`: a `VirtioNet` already exists (one driver instance per device; drop it first). A `VirtioNet` given to
    /// `mem::forget` keeps the claim forever (its device stays live and its memory lent).
    AlreadyClaimed,
    /// `init`: the device lacks a virtio structure capability of this `cfg_type`.
    MissingCapability(u8),
    /// `init`: the capability of this `cfg_type` is too short for its structure or does not lie inside its BAR.
    BadCapability(u8),
    /// `init`: mapping a BAR failed.
    Bar(BarError),
    /// `init`: a step of the virtio initialization failed (the device is left FAILED or reset).
    Init(InitError),
    /// `init`: the device reported something the driver checked impossible (a notify offset outside its
    /// capability): the device is left FAILED.
    BadDevice(&'static str),
    /// `init`: the device's MAC address is zero or multicast.
    BadMac([u8; 6]),
    /// DMA memory: a ring region at `init`, or a transmit buffer (`Exhausted`/`OutOfMemory`: retry later).
    Dma(DmaError),
    /// `send`: every transmit descriptor is in flight. Retry after the device completes some (`flush`).
    TxFull,
    /// `TxFrame::new`: longer than `MAX_FRAME` (a caller bug).
    FrameTooLong(usize),
    /// The device broke the ring protocol (a device bug); the queue pair is unusable: drop the device.
    Device(UsedError),
    /// An earlier `Device` error made the queue pair unusable.
    Broken,
}

/// The outcome of the `MQ_VQ_PAIRS_SET` command at init ([`VirtioNet::mq_status`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MqStatus {
    /// One pair was wanted, or the device offers no `MQ`: no command sent.
    NotUsed,
    /// The device acknowledged this many pairs.
    Set(u16),
    /// The device answered `ACK_ERR` (or another value): one pair stays active.
    Refused(u8),
    /// No answer within the timeout: one pair stays active (the command's memory stays with the device until reset;
    /// `init_multi` then resets the device and starts again with one pair).
    NoAnswer,
    /// The control queue's used ring broke the protocol: one pair stays active.
    Device(UsedError),
}

impl MqStatus {
    /// The status for `MQ_VQ_PAIRS_SET(count)` given the control command's outcome ([`VirtioNet::control`]).
    pub fn of_reply(reply: Result<Option<u8>, UsedError>, count: u16) -> MqStatus {
        match reply {
            Ok(Some(ctrl::ACK_OK)) => MqStatus::Set(count),
            Ok(Some(ack)) => MqStatus::Refused(ack),
            Ok(None) => MqStatus::NoAnswer,
            Err(e) => MqStatus::Device(e),
        }
    }
}

/// A frame `send` could not take, handed back with the reason.
#[derive(Debug)]
pub struct SendError {
    pub frame: TxFrame,
    pub error: NetError,
}

/// One instance at a time (4.1: one device). Set by `init`, cleared when the `VirtioNet` (or a failed init) is gone.
static CLAIMED: AtomicBool = AtomicBool::new(false);

/// Driver instances so far: a queue pair carries its instance's number, so it goes back only to its own device.
static INSTANCES: AtomicU32 = AtomicU32::new(0);

/// The live instance's number ([`NO_INSTANCE`] while none is): a pair arms its interrupt only while its instance is
/// live, so a pair left out when its device was dropped cannot re-aim the next instance's MSI-X entry (that entry's
/// owner caches its target and would not rewrite it: its wake-ups would go to the stale pair's core).
static LIVE_INSTANCE: AtomicU32 = AtomicU32::new(NO_INSTANCE);
const NO_INSTANCE: u32 = u32::MAX;

/// Holds `CLAIMED`; releases it on drop.
struct Claim(());

impl Claim {
    fn take() -> Result<Claim, NetError> {
        CLAIMED
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| NetError::AlreadyClaimed)?;
        Ok(Claim(()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Release: the device reset and the frees before it happen before a new `init` takes the claim.
        LIVE_INSTANCE.store(NO_INSTANCE, Ordering::Release);
        CLAIMED.store(false, Ordering::Release);
    }
}

/// The common configuration structure in its BAR (cold path: bounds-checked accesses).
struct Common {
    bar: &'static Mmio,
    base: u64,
}

impl CommonCfg for Common {
    fn read_u8(&self, offset: u16) -> u8 {
        self.bar.read_u8(self.base + u64::from(offset))
    }

    fn read_u16(&self, offset: u16) -> u16 {
        self.bar.read_u16(self.base + u64::from(offset))
    }

    fn read_u32(&self, offset: u16) -> u32 {
        self.bar.read_u32(self.base + u64::from(offset))
    }

    fn write_u8(&self, offset: u16, value: u8) {
        self.bar.write_u8(self.base + u64::from(offset), value)
    }

    fn write_u16(&self, offset: u16, value: u16) {
        self.bar.write_u16(self.base + u64::from(offset), value)
    }

    fn write_u32(&self, offset: u16, value: u32) {
        self.bar.write_u32(self.base + u64::from(offset), value)
    }
}

/// The first capability of `cfg_type`, at least `min_len` bytes long and inside its (mapped) BAR: the BAR mapping and
/// the structure's offset in it.
fn map_structure(
    device: &'static pci::Device,
    cfg_type: u8,
    min_len: u32,
) -> Result<(&'static Mmio, VirtioCap), NetError> {
    let cap = *device.info().virtio.find(cfg_type).ok_or(NetError::MissingCapability(cfg_type))?;
    if cap.length < min_len {
        return Err(NetError::BadCapability(cfg_type));
    }
    let bar = device.map_bar(usize::from(cap.bar)).map_err(NetError::Bar)?;
    if u64::from(cap.offset) + u64::from(cap.length) > bar.len() {
        return Err(NetError::BadCapability(cfg_type));
    }
    Ok((bar, cap))
}

/// Resets the device and waits for it, up to `RESET_TIMEOUT`.
fn reset(common: &Common) -> Result<(), InitError> {
    let deadline = time::now() + RESET_TIMEOUT;
    transport::reset(common, || {
        core::hint::spin_loop();
        time::now() < deadline
    })
}

/// A queue's memory as `setup_ring` made it: its region (zeroed), the ring layout at its start, the queue's
/// notification register, the offset of the driver's extra bytes after the rings, and the MSI-X vector (table entry)
/// the device took for the queue, if one was asked for and mapped.
struct RingMem {
    region: DmaRegion,
    layout: RingLayout,
    notify: Reg<u16>,
    extra_at: usize,
    vector: Option<u16>,
}

/// Allocates and enables queue `index` (after FEATURES_OK, before DRIVER_OK): at most `max` entries, `extra` bytes of
/// driver memory after the rings (at a `RING_ALIGN`ed offset) in the same region, and MSI-X table entry `vector` for
/// its interrupts (or `NO_VECTOR`).
fn setup_ring(
    common: &Common,
    notify_bar: &'static Mmio,
    notify_cap: &VirtioCap,
    index: u16,
    max: u16,
    extra: usize,
    vector: u16,
) -> Result<RingMem, NetError> {
    let size = transport::queue_size(common, index, max).map_err(NetError::Init)?;
    let layout = RingLayout::new(size).expect("virtio: queue_size returned a size that is no power of two");
    let extra_at = layout.total().next_multiple_of(RING_ALIGN);
    // Bus mastering is off until `VirtioNet::new` enables it after every queue exists (it clears it first), so on the
    // error paths below the region is simply dropped: the device cannot have written it.
    let region = DmaRegion::new(extra_at + extra, RegionAlign::Page).map_err(|e| {
        transport::fail(common);
        NetError::Dma(e)
    })?;
    let phys = region.phys().as_u64();
    let addrs = QueueAddrs {
        desc: phys + layout.desc_offset() as u64,
        driver: phys + layout.avail_offset() as u64,
        device: phys + layout.used_offset() as u64,
    };
    let (notify_off, vector) =
        transport::enable_queue_with_vector(common, index, size, addrs, vector).map_err(NetError::Init)?;
    let Some(notify) =
        transport::notify_offset(notify_cap.offset, notify_cap.length, notify_cap.notify_off_multiplier, notify_off)
            .and_then(|offset| notify_bar.reg::<u16>(offset))
    else {
        transport::fail(common);
        return Err(NetError::BadDevice("queue_notify_off outside the notify capability"));
    };
    Ok(RingMem { region, layout, notify, extra_at, vector })
}

/// One virtqueue: the ring (in a region given to the device), its notification register and index.
struct Vq {
    ring: SplitQueue,
    notify: Reg<u16>,
    index: u16,
    /// Freed only by `free` (after a confirmed reset, or while bus mastering was never on): dropping a `Vq` otherwise
    /// leaks it (the device may still write the rings).
    mem: ManuallyDrop<DmaRegion>,
    /// The MSI-X table entry the device took for this queue (`setup`'s `vector`), if any.
    vector: Option<u16>,
}

impl Vq {
    /// Allocates and enables data queue `index` (after FEATURES_OK, before DRIVER_OK), with MSI-X table entry `vector`
    /// (or `NO_VECTOR`).
    fn setup(
        common: &Common,
        notify_bar: &'static Mmio,
        notify_cap: &VirtioCap,
        index: u16,
        vector: u16,
    ) -> Result<Vq, NetError> {
        let RingMem { region, layout, notify, vector, .. } =
            setup_ring(common, notify_bar, notify_cap, index, QUEUE_SIZE, 0, vector)?;
        let base = region.ptr_at::<u8>(0).expect("virtio: a ring region of 0 bytes");
        // SAFETY: `base` is the start of a page-aligned region (≥ `RING_ALIGN`) of at least `layout.total()` bytes,
        // zeroed by `DmaRegion::new`, owned by the `Vq` below (in `ManuallyDrop`: freed only by `free`) and never
        // borrowed as a Rust reference: only the queue's raw pointers and the device touch it.
        let ring = unsafe { SplitQueue::new(base, layout) };
        Ok(Vq { ring, notify, index, mem: ManuallyDrop::new(region), vector })
    }

    /// Tells the device the queue has new buffers: a 16-bit write of the queue index (4.1.4.4.1).
    #[inline]
    fn kick(&self) {
        self.notify.write(self.index);
    }

    /// Returns every outstanding buffer to its pool and frees the rings. Only once the device cannot access them: after
    /// a confirmed reset, or if bus mastering was never enabled.
    fn free(mut self) {
        self.ring.drain_outstanding(|token| {
            // SAFETY: every outstanding token is a `BufId` this driver lent with `into_raw` and has not rebuilt (the
            // queue hands each token back once); the device is reset or never had bus mastering (`free`'s contract).
            drop(unsafe { DmaBuf::from_raw(token_to_id(token)) });
        });
        // SAFETY: `mem` is dropped once, here; the device cannot access it (`free`'s contract) and the queue, its only
        // other user, is consumed.
        unsafe { ManuallyDrop::drop(&mut self.mem) };
    }
}

/// Bytes after the control queue's rings: the command (at 0) and its ack byte (at `CTRL_ACK`).
const CTRL_ACK: usize = 32;
const CTRL_EXTRA: usize = 64;
const _: () = assert!(ctrl::MQ_VQ_PAIRS_SET_LEN <= CTRL_ACK && CTRL_ACK < CTRL_EXTRA);

/// The control queue (with `MQ`): its ring, and the command and ack bytes in the same region (module docs, DMA).
struct CtrlVq {
    queue: CtrlQueue,
    notify: Reg<u16>,
    index: u16,
    /// Offset of the command bytes in `mem`.
    cmd_at: usize,
    /// As `Vq::mem`: freed only by `free`.
    mem: ManuallyDrop<DmaRegion>,
}

impl CtrlVq {
    fn setup(common: &Common, notify_bar: &'static Mmio, notify_cap: &VirtioCap, index: u16) -> Result<Self, NetError> {
        let RingMem { region, layout, notify, extra_at, .. } =
            setup_ring(common, notify_bar, notify_cap, index, CTRL_QUEUE_SIZE, CTRL_EXTRA, NO_VECTOR)?;
        let base = region.ptr_at::<u8>(0).expect("virtio: a ring region of 0 bytes");
        // SAFETY: as in `Vq::setup`; the rings take the first `layout.total()` bytes, the command bytes come after
        // them (`extra_at`), so the queue's pointers and ours never overlap.
        let Some(queue) = (unsafe { CtrlQueue::new(base, layout) }) else {
            transport::fail(common);
            return Err(NetError::BadDevice("control queue of a single entry"));
        };
        Ok(CtrlVq { queue, notify, index, cmd_at: extra_at, mem: ManuallyDrop::new(region) })
    }

    /// Sends `cmd` and polls for the device's ack until `CTRL_TIMEOUT`: `Ok(Some(ack))`, `Ok(None)` without an answer.
    /// After DRIVER_OK only (5.1.6.5).
    fn command(&mut self, cmd: &[u8]) -> Result<Option<u8>, UsedError> {
        let (Some(cmd_ptr), Some(ack_ptr)) =
            (self.mem.ptr_at::<u8>(self.cmd_at), self.mem.ptr_at::<u8>(self.cmd_at + CTRL_ACK))
        else {
            unreachable!("virtio-net: the control region holds its command bytes (CTRL_EXTRA)");
        };
        debug_assert!(cmd.len() <= CTRL_ACK && !self.queue.in_flight());
        // SAFETY: `cmd.len() <= CTRL_ACK` bytes from `cmd_ptr`, and the ack byte, lie in this queue's region after its
        // rings (`setup`), which nothing else references; no command is in flight, so the device reads or writes
        // neither now. Volatile: the device reads the command and writes the ack (no Rust reference to them exists).
        unsafe {
            for (i, &b) in cmd.iter().enumerate() {
                cmd_ptr.add(i).write_volatile(b);
            }
            // Not a value the device sends: a missing write shows.
            ack_ptr.write_volatile(0xFF);
        }
        let phys = self.mem.phys().as_u64();
        let posted =
            self.queue.post((phys + self.cmd_at as u64, cmd.len() as u32), (phys + (self.cmd_at + CTRL_ACK) as u64, 1));
        match posted {
            Ok(true) => self.notify.write(self.index),
            Ok(false) => {}
            Err(_) => unreachable!("virtio-net: a control command posted while another is in flight or empty"),
        }
        let deadline = time::now() + CTRL_TIMEOUT;
        loop {
            if self.queue.poll()?.is_some() {
                // SAFETY: the device returned the chain (validated: one completion of head 0), so it no longer writes
                // the ack byte; the byte is in this queue's region (as above).
                return Ok(Some(unsafe { ack_ptr.read_volatile() }));
            }
            if time::now() >= deadline {
                return Ok(None);
            }
            core::hint::spin_loop();
        }
    }

    /// Frees the region. Only once the device cannot access it (as `Vq::free`).
    fn free(mut self) {
        // SAFETY: dropped once, here; the device cannot access it (`free`'s contract); the queue is consumed.
        unsafe { ManuallyDrop::drop(&mut self.mem) };
    }
}

/// The token of a lent buffer.
#[inline]
fn token_to_id(token: u32) -> BufId {
    // Tokens are `BufId::to_bits` values this driver stored; the queue returns only stored tokens.
    BufId::from_bits(token).expect("virtio-net: a token that is no buffer id")
}

/// Counters of one queue pair (owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetStats {
    pub rx_frames: u64,
    /// Received buffers dropped: shorter than the header or longer than the buffer.
    pub rx_dropped: u64,
    /// Pool shortages: refills that stopped early because the pool had no buffer, counted once per shortage (until a
    /// later refill gets a buffer again), not once per poll.
    pub rx_alloc_failures: u64,
    pub rx_notifies: u64,
    pub tx_frames: u64,
    pub tx_notifies: u64,
    /// Transmit buffers returned to the pool after the device completed them.
    pub tx_reclaimed: u64,
}

/// The receive and transmit queue of one core. `Send` (move it to its core), not `Sync`.
pub struct QueuePair {
    rx: Vq,
    tx: Vq,
    /// Which pair of its device (0-based: receiveq`pair+1`).
    pair: u16,
    /// The driver instance it belongs to (`VirtioNet::return_pair` takes back only its own).
    instance: u32,
    /// Refill once this many receive descriptors are free (a quarter of the ring).
    refill_batch: usize,
    broken: bool,
    /// The last refill ran out of pool buffers (`rx_alloc_failures` counts each shortage once, not every poll).
    rx_starved: bool,
    /// The receive queue's MSI-X entry (ADR 0009), if the device took a vector for it; `None`: the pair is polled only.
    irq: Option<MsixEntry>,
    /// The APIC ID `irq` is aimed at (`None`: not yet; the entry is masked until the first `arm_rx_interrupt`).
    irq_target: Option<u32>,
    stats: NetStats,
}

impl QueuePair {
    /// Takes the next received frame, `Ok(None)` if none arrived. Refills the receive ring when a quarter of it is
    /// free, and whenever nothing new arrived.
    #[inline]
    pub fn receive(&mut self) -> Result<Option<RxFrame>, NetError> {
        let frame = self.pop_rx()?;
        if frame.is_none() || self.rx.ring.num_free() >= self.refill_batch {
            self.refill_rx()?;
        }
        Ok(frame)
    }

    /// Hands up to `max` received frames to `f`, then refills the receive ring once. Returns how many.
    #[inline]
    pub fn receive_batch(&mut self, max: usize, mut f: impl FnMut(RxFrame)) -> Result<usize, NetError> {
        let mut n = 0;
        while n < max {
            match self.pop_rx()? {
                Some(frame) => {
                    f(frame);
                    n += 1;
                }
                None => break,
            }
        }
        self.refill_rx()?;
        Ok(n)
    }

    /// The next valid received frame, without refilling.
    #[inline]
    fn pop_rx(&mut self) -> Result<Option<RxFrame>, NetError> {
        if self.broken {
            return Err(NetError::Broken);
        }
        loop {
            let (token, used_len) = match self.rx.ring.pop_used() {
                Ok(None) => return Ok(None),
                Ok(Some(c)) => (c.token, c.len),
                Err(UsedError::BadLen { token, .. }) => (token, u32::MAX),
                Err(e) => {
                    self.broken = true;
                    return Err(NetError::Device(e));
                }
            };
            // SAFETY: the token is the `BufId` lent in `post_rx`; the queue validated the completion (id outstanding,
            // returned once), so the device is done with the buffer and this is its only `from_raw`.
            let buf = unsafe { DmaBuf::from_raw(token_to_id(token)) };
            match net::rx_frame_len(used_len, buf.len()) {
                Ok(len) => {
                    self.stats.rx_frames += 1;
                    return Ok(Some(RxFrame { buf, len }));
                }
                // The buffer goes back to the pool; try the next one.
                Err(_) => self.stats.rx_dropped += 1,
            }
        }
    }

    /// Posts receive buffers from this core's pool into every free descriptor, publishes them and notifies the device
    /// if it asks. Returns how many were posted (fewer if the pool ran dry: counted in `rx_alloc_failures`).
    pub fn refill_rx(&mut self) -> Result<usize, NetError> {
        let n = self.post_rx()?;
        if self.rx.ring.publish() {
            self.rx.kick();
            self.stats.rx_notifies += 1;
        }
        Ok(n)
    }

    /// Posts receive buffers without publishing them.
    fn post_rx(&mut self) -> Result<usize, NetError> {
        if self.broken {
            return Err(NetError::Broken);
        }
        let mut n = 0;
        while self.rx.ring.num_free() > 0 {
            let buf = match dma::alloc(SizeClass::Packet) {
                Ok(buf) => buf,
                Err(DmaError::NotReady) => return Err(NetError::Dma(DmaError::NotReady)),
                Err(_) => {
                    if !self.rx_starved {
                        self.rx_starved = true;
                        self.stats.rx_alloc_failures += 1;
                    }
                    break;
                }
            };
            self.rx_starved = false;
            let len = buf.len() as u32;
            let (phys, id) = buf.into_raw();
            if self.rx.ring.push(phys.as_u64(), len, Direction::DeviceWrites, id.to_bits()).is_err() {
                // Unreachable (a free descriptor, a 2 KiB buffer); take the buffer back rather than leak it.
                // SAFETY: lent just above and never given to the device.
                drop(unsafe { DmaBuf::from_raw(id) });
                break;
            }
            n += 1;
        }
        Ok(n)
    }

    /// Queues `frame` for transmission (zero copy: its buffer is lent to the device). Not visible to the device until
    /// [`flush`](Self::flush). `TxFull` (with the frame back) when every transmit descriptor is in flight even after
    /// taking back completed ones.
    #[inline]
    pub fn send(&mut self, frame: TxFrame) -> Result<(), SendError> {
        if self.broken {
            return Err(SendError { frame, error: NetError::Broken });
        }
        if self.tx.ring.num_free() == 0 {
            if let Err(error) = self.reclaim_tx() {
                return Err(SendError { frame, error });
            }
            if self.tx.ring.num_free() == 0 {
                return Err(SendError { frame, error: NetError::TxFull });
            }
        }
        let TxFrame { mut buf, len } = frame;
        if len < MIN_FRAME {
            // Runts are padded with zeros (the pool's buffers hold old data).
            if let Some(pad) = buf.as_bytes_mut().get_mut(NET_HDR_LEN + len..NET_HDR_LEN + MIN_FRAME) {
                pad.fill(0);
            }
        }
        // `TxFrame::new` checked `len <= MAX_FRAME`, so this is `Some`.
        let total = net::tx_buffer_len(len).unwrap_or(NET_HDR_LEN + MIN_FRAME) as u32;
        let (phys, id) = buf.into_raw();
        match self.tx.ring.push(phys.as_u64(), total, Direction::DeviceReads, id.to_bits()) {
            Ok(_) => {
                self.stats.tx_frames += 1;
                Ok(())
            }
            Err(_) => {
                // Unreachable: a descriptor is free and `total > 0`.
                // SAFETY: lent just above and never given to the device.
                let buf = unsafe { DmaBuf::from_raw(id) };
                Err(SendError { frame: TxFrame { buf, len }, error: NetError::TxFull })
            }
        }
    }

    /// Publishes every frame queued by `send` (one index store), notifies the device if it asks, then returns the
    /// transmit buffers the device completed to the pool. Returns whether it notified.
    #[inline]
    pub fn flush(&mut self) -> Result<bool, NetError> {
        if self.broken {
            return Err(NetError::Broken);
        }
        let notified = self.tx.ring.publish();
        if notified {
            self.tx.kick();
            self.stats.tx_notifies += 1;
        }
        self.reclaim_tx()?;
        Ok(notified)
    }

    /// Returns the transmit buffers the device completed to the pool; how many.
    pub fn reclaim_tx(&mut self) -> Result<usize, NetError> {
        if self.broken {
            return Err(NetError::Broken);
        }
        let mut n = 0;
        loop {
            let token = match self.tx.ring.pop_used() {
                Ok(None) => break,
                Ok(Some(c)) => c.token,
                // A device-read buffer has nothing to check the length against: free it anyway.
                Err(UsedError::BadLen { token, .. }) => token,
                Err(e) => {
                    self.broken = true;
                    return Err(NetError::Device(e));
                }
            };
            // SAFETY: the token is the `BufId` lent in `send`, completed once (validated by the queue): the device is
            // done reading it.
            drop(unsafe { DmaBuf::from_raw(token_to_id(token)) });
            n += 1;
        }
        self.stats.tx_reclaimed += n as u64;
        Ok(n)
    }

    pub fn stats(&self) -> NetStats {
        self.stats
    }

    /// Entries of the receive and transmit queue.
    pub fn sizes(&self) -> (u16, u16) {
        (self.rx.ring.size(), self.tx.ring.size())
    }

    /// Receive buffers posted (outstanding at the device, or completed and not yet taken).
    pub fn rx_posted(&self) -> usize {
        self.rx.ring.outstanding()
    }

    /// Transmit descriptors free for `send` now; takes back completed ones first if none is free (what a smoltcp
    /// `TxToken` needs before it commits to a frame).
    pub fn tx_free(&mut self) -> Result<usize, NetError> {
        if self.tx.ring.num_free() == 0 {
            self.reclaim_tx()?;
        }
        Ok(self.tx.ring.num_free())
    }

    /// Transmit buffers not yet returned to the pool.
    pub fn tx_in_flight(&self) -> usize {
        self.tx.ring.outstanding()
    }

    /// Whether a device error made the pair unusable.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Which pair of its device this is (0 = receiveq1/transmitq1).
    pub fn index(&self) -> u16 {
        self.pair
    }

    /// Before the owner core sleeps (ADR 0009): asks the device for an interrupt at the next received frame, aimed at
    /// this core (`DEVICE_VECTOR`; the MSI-X entry is re-aimed when the pair's core changed), then a full fence, so a
    /// following [`rx_pending`](Self::rx_pending) and the device's flag check cannot both miss a frame. `false`
    /// (nothing changed) if this pair cannot interrupt: no MSI-X vector, a core MSI cannot name, a broken pair, or no
    /// receive buffer posted (nothing could arrive to wake it), or its device was dropped: keep polling. Interrupts
    /// off, owner core only.
    pub fn arm_rx_interrupt(&mut self) -> bool {
        let Some(entry) = self.irq else { return false };
        if self.broken || self.rx.ring.outstanding() == 0 {
            return false;
        }
        if LIVE_INSTANCE.load(Ordering::Acquire) != self.instance {
            // Its device was dropped (the entry may belong to the next instance now): polled for good.
            self.irq = None;
            return false;
        }
        let Some(apic) = apic_id_of(get_cpu_id()) else { return false };
        if self.irq_target != Some(apic) {
            if !entry.target(apic, DEVICE_VECTOR) {
                // An APIC ID above 254 (`new` logged it, interrupts are off here): this pair stays polled for good.
                entry.mask();
                self.irq = None;
                return false;
            }
            self.irq_target = Some(apic);
        }
        self.rx.ring.enable_interrupts();
        true
    }

    /// Suppresses the receive queue's interrupt again (after the sleep, whatever ended it). One the device already
    /// decided on may still arrive: the handler only counts it.
    #[inline]
    pub fn disarm_rx_interrupt(&mut self) {
        if self.irq.is_some() {
            self.rx.ring.disable_interrupts();
        }
    }

    /// Whether a received frame waits in the used ring (the sleep re-check after `arm_rx_interrupt`).
    #[inline]
    pub fn rx_pending(&self) -> bool {
        self.rx.ring.has_used()
    }

    /// The receive queue's MSI-X entry, if it has one (tests, diagnostics).
    pub fn rx_interrupt(&self) -> Option<MsixEntry> {
        self.irq
    }

    /// Whether the receive queue asks the device for interrupts now (tests, diagnostics).
    pub fn rx_interrupt_armed(&self) -> bool {
        self.rx.ring.interrupts_enabled()
    }
}

/// A received frame: owns the `DmaBuf` the device wrote. Dropping it (on any core) returns the buffer to its pool.
#[derive(Debug)]
pub struct RxFrame {
    buf: DmaBuf,
    /// Frame bytes after the virtio-net header.
    len: usize,
}

impl RxFrame {
    /// The Ethernet frame (destination MAC first, no FCS).
    #[inline]
    pub fn frame(&self) -> &[u8] {
        &self.buf.as_bytes()[NET_HDR_LEN..NET_HDR_LEN + self.len]
    }

    /// The frame, mutable (e.g. to turn it into a reply in place).
    #[inline]
    pub fn frame_mut(&mut self) -> &mut [u8] {
        &mut self.buf.as_bytes_mut()[NET_HDR_LEN..NET_HDR_LEN + self.len]
    }

    #[inline]
    #[allow(clippy::len_without_is_empty, reason = "a frame of 0 bytes is just a header; is_empty adds nothing")]
    pub fn len(&self) -> usize {
        self.len
    }

    /// The buffer holding the frame.
    pub fn buf(&self) -> &DmaBuf {
        &self.buf
    }

    /// Gives up the frame for another core (zero copy): its buffer's id and the frame length, for
    /// [`from_raw`](Self::from_raw) there. Never rebuilding it leaks the buffer.
    #[inline]
    pub fn into_raw(self) -> (BufId, usize) {
        let RxFrame { buf, len } = self;
        let (_, id) = buf.into_raw();
        (id, len)
    }

    /// Rebuilds a frame given up with [`into_raw`](Self::into_raw), on any core. A `len` that does not fit the buffer
    /// after the header (not what `into_raw` returned) drops the buffer and returns `None`.
    ///
    /// # Safety
    ///
    /// As `DmaBuf::from_raw`: `id` came from `into_raw` and this is its only rebuild.
    #[inline]
    pub unsafe fn from_raw(id: BufId, len: usize) -> Option<RxFrame> {
        // SAFETY: forwarded from the caller (no device holds a frame given up by `into_raw`).
        let buf = unsafe { DmaBuf::from_raw(id) };
        // Receive buffers are packet-class (2 KiB), far longer than the header.
        debug_assert!(buf.len() >= NET_HDR_LEN, "virtio-net: a {}-byte receive buffer", buf.len());
        (len <= buf.len().saturating_sub(NET_HDR_LEN)).then_some(RxFrame { buf, len })
    }

    /// A frame holding a copy of `frame`, in a buffer of this core's packet pool (a frame delivered to several cores;
    /// tests build received frames this way). `FrameTooLong` above `MAX_FRAME`.
    pub fn copy_of(frame: &[u8]) -> Result<RxFrame, NetError> {
        if frame.len() > MAX_FRAME {
            return Err(NetError::FrameTooLong(frame.len()));
        }
        let mut buf = dma::alloc(SizeClass::Packet).map_err(NetError::Dma)?;
        let bytes = buf.as_bytes_mut();
        bytes[..NET_HDR_LEN].fill(0);
        bytes[NET_HDR_LEN..NET_HDR_LEN + frame.len()].copy_from_slice(frame);
        Ok(RxFrame { buf, len: frame.len() })
    }
}

/// A frame being built for transmission, in a `DmaBuf` with a zeroed virtio-net header in front.
#[derive(Debug)]
pub struct TxFrame {
    buf: DmaBuf,
    len: usize,
}

impl TxFrame {
    /// A frame of `len` bytes (≤ `MAX_FRAME`; contents are whatever the buffer held: write all of it) from this core's
    /// packet pool.
    #[inline]
    pub fn new(len: usize) -> Result<TxFrame, NetError> {
        if len > MAX_FRAME {
            return Err(NetError::FrameTooLong(len));
        }
        let mut buf = dma::alloc(SizeClass::Packet).map_err(NetError::Dma)?;
        buf.as_bytes_mut()[..NET_HDR_LEN].fill(0);
        Ok(TxFrame { buf, len })
    }

    /// The frame bytes to fill in.
    #[inline]
    pub fn frame_mut(&mut self) -> &mut [u8] {
        &mut self.buf.as_bytes_mut()[NET_HDR_LEN..NET_HDR_LEN + self.len]
    }

    #[inline]
    pub fn frame(&self) -> &[u8] {
        &self.buf.as_bytes()[NET_HDR_LEN..NET_HDR_LEN + self.len]
    }

    #[inline]
    #[allow(clippy::len_without_is_empty, reason = "mirrors RxFrame")]
    pub fn len(&self) -> usize {
        self.len
    }
}

/// The virtio-net device: configuration, MAC address, and its queue pairs (and the control queue with `MQ`). At most
/// one exists ([`init`]).
pub struct VirtioNet {
    pci: &'static pci::Device,
    common: Common,
    /// Device-specific configuration: its BAR and the offset of the structure.
    config: (&'static Mmio, u64),
    mac: [u8; 6],
    features: u64,
    /// The pairs set up, by index; `None` while a core holds it (`take_pair`). Taken apart in `drop`.
    pairs: Vec<Option<QueuePair>>,
    /// Pairs the device steers to (`MQ_VQ_PAIRS_SET` acknowledged; 1 without `MQ` or after a refusal).
    active: u16,
    /// `max_virtqueue_pairs` (1 without `MQ`).
    max_pairs: u16,
    mq: MqStatus,
    /// The control queue (with `MQ`); freed like the pairs.
    ctrl: Option<CtrlVq>,
    /// The MSI-X table, enabled at init (every entry masked until a pair's owner aims it); disabled on drop.
    msix: Option<MsixTable>,
    instance: u32,
    /// Bus mastering was enabled: memory given to the device is freed only after a confirmed reset.
    bus_master: bool,
    /// Dropped last: the next `init` may start only after this one's reset and frees.
    _claim: Claim,
}

/// Brings up the first virtio-net device with one queue pair (module docs). Call once the DMA pools are up
/// (`dma::init`), on the core that will poll the queue pair: the first receive buffers come from the calling core's
/// pool and every refill from the polling core's, so calling it elsewhere leaves those first buffers to drain back
/// through remote frees.
pub fn init() -> Result<VirtioNet, NetError> {
    init_multi(1)
}

/// [`init`] with up to `pairs` queue pairs (one per serving core): as many as the device offers (`MQ`, its
/// `max_virtqueue_pairs`), at least one. Call on the core that will poll pair 0.
///
/// If `MQ_VQ_PAIRS_SET` got no answer, or the control queue broke the ring protocol, the device is reset (dropped) and
/// brought up again with one pair and without `CTRL_VQ`/`MQ`, so no command stays posted to a live device.
pub fn init_multi(pairs: u16) -> Result<VirtioNet, NetError> {
    let device = pci::find(VIRTIO_VENDOR_ID, VIRTIO_NET_DEVICE_ID).next().ok_or(NetError::NoDevice)?;
    let net = VirtioNet::new(device, pairs.clamp(1, MAX_PAIRS))?;
    match net.mq_status() {
        MqStatus::NoAnswer | MqStatus::Device(_) => {
            warn!("virtio-net: control queue failed ({:?}); resetting the device for one queue pair", net.mq_status());
            drop(net);
            VirtioNet::new(device, 1)
        }
        _ => Ok(net),
    }
}

impl VirtioNet {
    fn new(device: &'static pci::Device, wanted: u16) -> Result<VirtioNet, NetError> {
        let start = time::now();
        let claim = Claim::take()?;
        // Skips `NO_INSTANCE` (after 2^32 inits).
        let mut instance = INSTANCES.fetch_add(1, Ordering::Relaxed);
        if instance == NO_INSTANCE {
            instance = INSTANCES.fetch_add(1, Ordering::Relaxed);
        }
        LIVE_INSTANCE.store(instance, Ordering::Release);
        let (common_bar, common_cap) = map_structure(device, virtio_cfg::COMMON, transport::common::LEN)?;
        let (notify_bar, notify_cap) = map_structure(device, virtio_cfg::NOTIFY, 2)?;
        let (config_bar, config_cap) = map_structure(device, virtio_cfg::DEVICE, net::config::LEN)?;
        device.enable_memory();
        let common = Common { bar: common_bar, base: u64::from(common_cap.offset) };
        // No DMA until every queue and the MAC check succeeded (whatever the firmware or a previous driver left), so
        // every failure before `enable_bus_master` below can free what it allocated.
        device.disable_bus_master();

        reset(&common).map_err(NetError::Init)?;
        let features = transport::negotiate_with(&common, |offered| {
            transport::select_features(offered, net::accept_features(offered, wanted > 1), REQUIRED_FEATURES)
        })
        .map_err(NetError::Init)?;
        transport::disable_config_msix(&common).map_err(NetError::Init)?;
        let config = (config_bar, u64::from(config_cap.offset));
        let (max_pairs, ctrl_index) = if features & net_feature::MQ != 0 {
            if config_cap.length < net::config::LEN_MQ {
                transport::fail(&common);
                return Err(NetError::BadCapability(virtio_cfg::DEVICE));
            }
            let (bar, base) = config;
            let max =
                transport::read_config(&common, || bar.read_u16(base + u64::from(net::config::MAX_VIRTQUEUE_PAIRS)))
                    .map_err(NetError::Init)?;
            let Some(ctrl_index) = net::ctrl_queue(max) else {
                transport::fail(&common);
                return Err(NetError::BadDevice("max_virtqueue_pairs outside 1..=0x8000"));
            };
            (max, Some(ctrl_index))
        } else {
            (1, None)
        };
        let count = net::pairs_to_use(wanted, max_pairs);
        let mut pairs = Vec::with_capacity(usize::from(count));
        // MSI-X (ADR 0009), enabled with every entry masked before the queues get their vectors (Linux's order; with
        // vhost, QEMU sets up the interrupt routes at DRIVER_OK for the vectors in use then). Receive queue N gets
        // table entry N; past the table, without one, or if the device does not take it, the pair is polled only.
        let msix = match MsixTable::new(device) {
            Ok(table) if !table.is_empty() => {
                table.enable();
                // Logged here, not where a pair arms (interrupts off there): such a core's pair stays polled.
                let unnamed = (0..crate::cpu::cpu_count())
                    .filter(|&cpu| apic_id_of(cpu).is_none_or(|id| id > pci_crate::MSI_MAX_APIC_ID))
                    .count();
                if unnamed != 0 {
                    warn!("virtio-net: {unnamed} cores have an APIC ID MSI cannot name; their pairs keep polling");
                }
                Some(table)
            }
            Ok(_) => None,
            Err(e) => {
                warn!("virtio-net: no MSI-X ({e:?}); idle cores keep polling");
                None
            }
        };
        // Before bus mastering: what was built is freed at once (the device cannot have written it).
        let fail = |common: &Common, vqs: Vec<Vq>, e: NetError| {
            release(common, device, vqs, None, msix, false);
            e
        };
        for pair in 0..count {
            // `count <= max_pairs <= 0x8000`, so both indices fit (`net::ctrl_queue` succeeded or `count` is 1).
            let (Some(rx_index), Some(tx_index)) = (net::rx_queue(pair), net::tx_queue(pair)) else {
                unreachable!("virtio-net: pair {pair} has no queue index");
            };
            let rx_vector = msix.filter(|table| pair < table.len()).map_or(NO_VECTOR, |_| pair);
            let rx = match Vq::setup(&common, notify_bar, &notify_cap, rx_index, rx_vector) {
                Ok(rx) => rx,
                Err(e) => return Err(fail(&common, take_vqs(&mut pairs), e)),
            };
            let tx = match Vq::setup(&common, notify_bar, &notify_cap, tx_index, NO_VECTOR) {
                Ok(tx) => tx,
                Err(e) => {
                    let mut all = take_vqs(&mut pairs);
                    all.push(rx);
                    return Err(fail(&common, all, e));
                }
            };
            let refill_batch = (usize::from(rx.ring.size()) / 4).max(1);
            let irq = rx.vector.and_then(|v| msix?.entry(v));
            if let Some(entry) = irq {
                // Masked by `enable` already; again in case a vector was taken that `enable` did not reach.
                entry.mask();
            }
            pairs.push(Some(QueuePair {
                rx,
                tx,
                pair,
                instance,
                refill_batch,
                broken: false,
                rx_starved: false,
                irq,
                irq_target: None,
                stats: NetStats::default(),
            }));
        }
        let ctrl = match ctrl_index {
            Some(index) => match CtrlVq::setup(&common, notify_bar, &notify_cap, index) {
                Ok(ctrl) => Some(ctrl),
                Err(e) => return Err(fail(&common, take_vqs(&mut pairs), e)),
            },
            None => None,
        };
        // From here, `VirtioNet`'s drop resets the device and frees or leaks everything.
        let mut net = VirtioNet {
            pci: device,
            common,
            config,
            mac: [0; 6],
            features,
            pairs,
            active: 1,
            max_pairs,
            mq: MqStatus::NotUsed,
            ctrl,
            msix,
            instance,
            bus_master: false,
            _claim: claim,
        };
        let (bar, base) = net.config;
        net.mac = transport::read_config(&net.common, || {
            core::array::from_fn(|i| bar.read_u8(base + u64::from(net::config::MAC) + i as u64))
        })
        .map_err(NetError::Init)?;
        if net.mac == [0; 6] || net.mac[0] & 1 != 0 {
            transport::fail(&net.common);
            return Err(NetError::BadMac(net.mac));
        }
        // SAFETY: from now on the device may DMA to every address it was given: the three rings of each queue and the
        // control queue's rings and command bytes (in regions owned by `net`'s pairs and `ctrl`), the receive buffers
        // about to be posted (lent with `into_raw` until their completion), and read the transmit buffers (lent the
        // same way). `bus_master` is set first, so every path from here (errors included) ends in `Drop`, which
        // frees that memory only after the device confirmed a reset and otherwise leaks it. There is no IOMMU;
        // nothing else was programmed into the device.
        net.bus_master = true;
        unsafe { device.enable_bus_master() };
        // Pair 0's receive buffers before DRIVER_OK, published but not notified (no notification before DRIVER_OK).
        // The other pairs are filled by their owner cores, from their own pools (module docs).
        let first = net.pairs.first_mut().and_then(Option::as_mut).expect("virtio-net: pair 0 was set up");
        first.post_rx()?;
        let _ = first.rx.ring.publish();
        transport::driver_ok(&net.common).map_err(NetError::Init)?;
        let first = net.pairs.first_mut().and_then(Option::as_mut).expect("virtio-net: pair 0 was set up");
        first.rx.kick();
        first.stats.rx_notifies += 1;
        let posted = first.rx.ring.outstanding();
        let sizes = (first.rx.ring.size(), first.tx.ring.size());
        let with_irq = net.pairs.iter().flatten().filter(|p| p.irq.is_some()).count();
        if count > 1 {
            let _ = net.set_pairs(count);
        }
        info!(
            "virtio-net {}: MAC {}, features {:#x}, {} queue pairs of {}+{} ({} active, device max {}, {:?}, {} with \
             an MSI-X receive vector), {} receive buffers posted, up in {} us",
            device.bdf(),
            MacDisplay(net.mac),
            net.features,
            count,
            sizes.0,
            sizes.1,
            net.active,
            net.max_pairs,
            net.mq,
            with_irq,
            posted,
            (time::now() - start).as_micros()
        );
        Ok(net)
    }

    /// Sends `MQ_VQ_PAIRS_SET(count)` and records the outcome ([`mq_status`](Self::mq_status)); the active pairs
    /// become `count` only on the device's `ACK_OK`. Init does this with several pairs; call it again (control path)
    /// only before any pair is handed out. `None` (nothing sent) without a control queue, with a command still posted
    /// (an earlier one got no answer), or for a `count` outside `1..=` the pairs set up.
    pub fn set_pairs(&mut self, count: u16) -> Option<MqStatus> {
        if count == 0 || usize::from(count) > self.pairs.len() {
            return None;
        }
        let cmd = ctrl::mq_vq_pairs_set(count)?;
        self.mq = MqStatus::of_reply(self.control(&cmd)?, count);
        if self.mq == MqStatus::Set(count) {
            self.active = count;
        } else {
            warn!("virtio-net: the device did not take {count} queue pairs ({:?})", self.mq);
        }
        Some(self.mq)
    }

    /// Sends the control command `cmd` (class, command, data; virtio 1.2 5.1.6.5) and polls for the device's ack until
    /// `CTRL_TIMEOUT`: `Ok(Some(ack))`, `Ok(None)` without an answer (the command then stays posted until a reset),
    /// `Err` if the control queue broke the ring protocol. `None` (nothing sent) without a control queue (`CTRL_VQ`
    /// not negotiated), with a command still posted, or for a `cmd` of 0 or more than 32 bytes. Control path, after
    /// init (DRIVER_OK).
    pub fn control(&mut self, cmd: &[u8]) -> Option<Result<Option<u8>, UsedError>> {
        let ctrl = self.ctrl.as_mut()?;
        if cmd.is_empty() || cmd.len() > CTRL_ACK || ctrl.queue.in_flight() {
            return None;
        }
        Some(ctrl.command(cmd))
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// The negotiated features (`VERSION_1 | MAC`, plus `STATUS` if offered, plus `CTRL_VQ | MQ` with several pairs).
    pub fn features(&self) -> u64 {
        self.features
    }

    /// The PCI function.
    pub fn pci(&self) -> &'static pci::Device {
        self.pci
    }

    /// Queue pairs the device steers received frames to (pairs `0..pairs()`); 1 without `MQ`.
    pub fn pairs(&self) -> u16 {
        self.active
    }

    /// The device's `max_virtqueue_pairs` (1 without `MQ`).
    pub fn max_pairs(&self) -> u16 {
        self.max_pairs
    }

    /// The MSI-X table, if the device has one (enabled at init).
    pub fn msix(&self) -> Option<MsixTable> {
        self.msix
    }

    /// What became of `MQ_VQ_PAIRS_SET` at init.
    pub fn mq_status(&self) -> MqStatus {
        self.mq
    }

    /// Takes pair `index` out for a core to poll (`None` if there is no such active pair or it is out already). Move
    /// it to its core; give it back with [`return_pair`](Self::return_pair) before dropping the device (module docs).
    pub fn take_pair(&mut self, index: u16) -> Option<QueuePair> {
        if index >= self.active {
            return None;
        }
        self.pairs.get_mut(usize::from(index))?.take()
    }

    /// Puts back a pair `take_pair` handed out. Refused (handed back) for a pair of another driver instance or one
    /// already back.
    #[allow(clippy::result_large_err, reason = "cold path; the refused pair goes back to the caller, by value")]
    pub fn return_pair(&mut self, pair: QueuePair) -> Result<(), QueuePair> {
        if pair.instance != self.instance {
            return Err(pair);
        }
        match self.pairs.get_mut(usize::from(pair.pair)) {
            Some(slot @ None) => {
                *slot = Some(pair);
                Ok(())
            }
            _ => Err(pair),
        }
    }

    /// Pairs out with a core now.
    pub fn pairs_out(&self) -> usize {
        self.pairs.iter().filter(|p| p.is_none()).count()
    }

    /// The link state from the device configuration, `None` without the `STATUS` feature.
    pub fn link_up(&self) -> Option<Result<bool, NetError>> {
        if self.features & net_feature::STATUS == 0 {
            return None;
        }
        let (bar, base) = self.config;
        let status = transport::read_config(&self.common, || bar.read_u16(base + u64::from(net::config::STATUS)));
        Some(status.map(|s| s & net::config::S_LINK_UP != 0).map_err(NetError::Init))
    }

    /// The device status register.
    pub fn device_status(&self) -> u8 {
        transport::device_status(&self.common)
    }

    /// Whether the device asks for a reset (DEVICE_NEEDS_RESET): drop it and `init` again.
    pub fn needs_reset(&self) -> bool {
        self.device_status() & status::DEVICE_NEEDS_RESET != 0
    }

    /// Pair 0 (tests and single-queue users).
    ///
    /// # Panics
    ///
    /// If pair 0 was taken out (`take_pair`).
    #[inline]
    pub fn queues(&mut self) -> &mut QueuePair {
        self.pairs.first_mut().and_then(Option::as_mut).expect("virtio-net: queue pair 0 was taken out")
    }

    /// Pair 0, shared (tests).
    #[cfg(test)]
    pub(crate) fn queues_ref(&self) -> &QueuePair {
        self.pairs.first().and_then(Option::as_ref).expect("virtio-net: queue pair 0 was taken out")
    }
}

/// The queues of every pair still in `pairs`.
fn take_vqs(pairs: &mut Vec<Option<QueuePair>>) -> Vec<Vq> {
    let mut vqs = Vec::with_capacity(2 * pairs.len());
    for pair in pairs.drain(..).flatten() {
        vqs.push(pair.rx);
        vqs.push(pair.tx);
    }
    vqs
}

impl Drop for VirtioNet {
    fn drop(&mut self) {
        let out = self.pairs_out();
        if out > 0 {
            warn!("virtio-net: dropped with {out} queue pairs still out; their rings and buffers leak");
        }
        let vqs = take_vqs(&mut self.pairs);
        release(&self.common, self.pci, vqs, self.ctrl.take(), self.msix, self.bus_master);
    }
}

/// Resets the device, clears bus mastering and disables MSI-X (every entry masked). Frees every lent buffer and ring if
/// the reset completed or bus mastering was never enabled (`bus_master` false: the device cannot have written them);
/// otherwise leaks them (the device may still write them).
fn release(
    common: &Common,
    pci: &pci::Device,
    vqs: Vec<Vq>,
    ctrl: Option<CtrlVq>,
    msix: Option<MsixTable>,
    bus_master: bool,
) {
    let reset_ok = reset(common).is_ok();
    // After a timeout too: stop new DMA even if the memory must stay leaked.
    pci.disable_bus_master();
    if let Some(table) = msix {
        table.disable();
    }
    if reset_ok || !bus_master {
        vqs.into_iter().for_each(Vq::free);
        ctrl.into_iter().for_each(CtrlVq::free);
    } else {
        warn!("virtio-net: the device did not complete its reset; leaking its rings and buffers");
        // `Vq`s and `CtrlVq`s leak their regions when dropped (`ManuallyDrop`).
    }
}

/// `aa:bb:cc:dd:ee:ff`.
pub struct MacDisplay(pub [u8; 6]);

impl core::fmt::Display for MacDisplay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}
