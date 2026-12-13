//! virtio-net (roadmap 4.1, ADR 0003): a polled driver for the modern virtio-pci network device (QEMU
//! `virtio-net-pci,disable-legacy=on`, 1af4:1041) with one receive and one transmit queue, raw Ethernet frames, no
//! interrupts. The device logic (init steps, split rings, header and length rules) is `crates/virtio` (`virtio_core`);
//! this module maps the device's structures, provides the DMA memory and moves frames in `DmaBuf`s without copying.
//!
//! # Use
//!
//! [`init`] (lazily, on the core that will poll: boot does not wait for it) claims the first virtio-net function,
//! runs the virtio 1.2 3.1.1 sequence (reset, ACKNOWLEDGE, DRIVER, features `VERSION_1 | MAC (| STATUS)`, FEATURES_OK,
//! queues 0 and 1 with no MSI-X vector, bus mastering, receive buffers posted, DRIVER_OK) and returns the only
//! [`VirtioNet`]; a second `init` while it lives is `AlreadyClaimed`. Dropping it resets the device and frees
//! everything (or, if the reset does not complete, leaks the memory the device may still write).
//!
//! The hot path is [`QueuePair`] (`&mut self`, `Send`, not `Sync`: one core owns it; 4.3 gives each core its own):
//!
//! - Receive: [`QueuePair::receive`] / [`receive_batch`](QueuePair::receive_batch) hand out [`RxFrame`]s, each owning
//!   the `DmaBuf` the device wrote (frame at offset 12, after the virtio-net header). Dropping a frame returns its
//!   buffer to the pool of the core that allocated it (lock-free from any core); the queue is refilled from this
//!   core's pool in batches (a quarter of the ring, or whenever a poll finds nothing new), one publish and at most one
//!   notification per refill.
//! - Transmit: [`TxFrame::new`] takes a `DmaBuf` and zeroes the header; the caller writes the frame in place;
//!   [`QueuePair::send`] pads runts to 60 bytes and posts the buffer (lent to the device until it is done); one
//!   [`QueuePair::flush`] publishes the batch with one index store, notifies the device if it asks for it, and returns
//!   completed buffers to the pool.
//!
//! No allocation beyond the per-core DMA pools, no locks, no copies. Queues are polled: `avail.flags` asks the device
//! for no interrupts and no MSI-X vector is assigned.
//!
//! # DMA contract (`dma` module docs)
//!
//! Rings live in one zeroed `DmaRegion` per queue, reached only through the raw pointers inside `SplitQueue` (atomic
//! indices, volatile entries; no `view`/`as_bytes` borrow while the device is live). Receive buffers are lent with
//! `DmaBuf::into_raw` and rebuilt with `from_raw` once their used entry was validated (id in range and outstanding,
//! length within the buffer), so no CPU reference exists while the device writes them. Transmit buffers are lent too
//! (the device only reads them), so the caller cannot free one under the device. Bus mastering is cleared at the start
//! of `init` and enabled only once both queues exist and the MAC checked out; memory given to the device is freed
//! after a reset the device confirmed (then bus mastering is cleared again), or at once if bus mastering was never on;
//! otherwise it is leaked.
//!
//! A device that breaks the ring protocol (bad id, double completion, index overrun) makes the queue pair return
//! [`NetError::Device`] once and [`NetError::Broken`] afterwards: the caller drops the device (reset) and may `init`
//! again.

use core::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, Ordering},
};

use pci_crate::{VIRTIO_VENDOR_ID, VirtioCap, virtio_cfg};
use virtio_core::{
    net::{self, MAX_FRAME, MIN_FRAME, NET_HDR_LEN, REQUIRED_FEATURES, SUPPORTED_FEATURES, net_feature},
    queue::{Direction, RingLayout, SplitQueue, UsedError},
    status,
    transport::{self, CommonCfg, InitError, QueueAddrs},
};

use crate::{
    dma::{self, BufId, DmaBuf, DmaError, DmaRegion, RegionAlign, SizeClass},
    pci::{self, BarError, Mmio, Reg},
    time::{self, Duration},
};

#[cfg(test)]
mod tests;
/// Test hook (`net`'s device-fault tests): see `tests::inject_tx_used_overrun`.
#[cfg(test)]
pub(crate) use tests::inject_tx_used_overrun;

/// PCI device ID of a modern (virtio 1.x only) network device: 0x1040 + device type 1.
pub const VIRTIO_NET_DEVICE_ID: u16 = 0x1041;

/// Entries per queue we ask for (capped by the device's maximum; QEMU's is 256). Each posted receive buffer is a
/// 2 KiB `Packet` buffer, so a full receive ring holds 512 KiB of this core's pool.
pub const QUEUE_SIZE: u16 = 256;

/// How long a reset may take before the device is given up (QEMU resets synchronously).
const RESET_TIMEOUT: Duration = Duration::from_millis(100);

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

/// A frame `send` could not take, handed back with the reason.
#[derive(Debug)]
pub struct SendError {
    pub frame: TxFrame,
    pub error: NetError,
}

/// One instance at a time (4.1: one device). Set by `init`, cleared when the `VirtioNet` (or a failed init) is gone.
static CLAIMED: AtomicBool = AtomicBool::new(false);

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

/// One virtqueue: the ring (in a region given to the device), its notification register and index.
struct Vq {
    ring: SplitQueue,
    notify: Reg<u16>,
    index: u16,
    /// Freed only by `free` (after a confirmed reset, or while bus mastering was never on): dropping a `Vq` otherwise
    /// leaks it (the device may still write the rings).
    mem: ManuallyDrop<DmaRegion>,
}

impl Vq {
    /// Allocates and enables queue `index` (after FEATURES_OK, before DRIVER_OK).
    fn setup(common: &Common, notify_bar: &'static Mmio, notify_cap: &VirtioCap, index: u16) -> Result<Vq, NetError> {
        let size = transport::queue_size(common, index, QUEUE_SIZE).map_err(NetError::Init)?;
        let layout = RingLayout::new(size).expect("virtio: queue_size returned a size that is no power of two");
        // Bus mastering is off until `VirtioNet::new` enables it after both queues exist (it clears it first), so on
        // the error paths below the region is simply dropped: the device cannot have written it.
        let region = DmaRegion::new(layout.total(), RegionAlign::Page).map_err(|e| {
            transport::fail(common);
            NetError::Dma(e)
        })?;
        let base = region.ptr_at::<u8>(0).expect("virtio: a ring region of 0 bytes");
        let phys = region.phys().as_u64();
        let addrs = QueueAddrs {
            desc: phys + layout.desc_offset() as u64,
            driver: phys + layout.avail_offset() as u64,
            device: phys + layout.used_offset() as u64,
        };
        let notify_off = transport::enable_queue(common, index, size, addrs).map_err(NetError::Init)?;
        let Some(notify) = transport::notify_offset(
            notify_cap.offset,
            notify_cap.length,
            notify_cap.notify_off_multiplier,
            notify_off,
        )
        .and_then(|offset| notify_bar.reg::<u16>(offset)) else {
            transport::fail(common);
            return Err(NetError::BadDevice("queue_notify_off outside the notify capability"));
        };
        // SAFETY: `base` is the start of a page-aligned region (≥ `RING_ALIGN`) of at least `layout.total()` bytes,
        // zeroed by `DmaRegion::new`, owned by the `Vq` below (in `ManuallyDrop`: freed only by `free`) and never
        // borrowed as a Rust reference: only the queue's raw pointers and the device touch it.
        let ring = unsafe { SplitQueue::new(base, layout) };
        Ok(Vq { ring, notify, index, mem: ManuallyDrop::new(region) })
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
    /// Refill once this many receive descriptors are free (a quarter of the ring).
    refill_batch: usize,
    broken: bool,
    /// The last refill ran out of pool buffers (`rx_alloc_failures` counts each shortage once, not every poll).
    rx_starved: bool,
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

/// The virtio-net device: configuration, MAC address, and its queue pair. At most one exists ([`init`]).
pub struct VirtioNet {
    pci: &'static pci::Device,
    common: Common,
    /// Device-specific configuration: its BAR and the offset of the structure.
    config: (&'static Mmio, u64),
    mac: [u8; 6],
    features: u64,
    /// Taken apart in `drop` (freed after a confirmed reset, or at once if bus mastering was never enabled).
    queues: ManuallyDrop<QueuePair>,
    /// Bus mastering was enabled: memory given to the device is freed only after a confirmed reset.
    bus_master: bool,
    /// Dropped last: the next `init` may start only after this one's reset and frees.
    _claim: Claim,
}

/// Brings up the first virtio-net device (module docs). Call once the DMA pools are up (`dma::init`), on the core
/// that will poll the queue pair: the first receive buffers come from the calling core's pool and every refill from
/// the polling core's, so calling it elsewhere leaves those first buffers to drain back through remote frees.
pub fn init() -> Result<VirtioNet, NetError> {
    let device = pci::find(VIRTIO_VENDOR_ID, VIRTIO_NET_DEVICE_ID).next().ok_or(NetError::NoDevice)?;
    VirtioNet::new(device)
}

impl VirtioNet {
    fn new(device: &'static pci::Device) -> Result<VirtioNet, NetError> {
        let start = time::now();
        let claim = Claim::take()?;
        let (common_bar, common_cap) = map_structure(device, virtio_cfg::COMMON, transport::common::LEN)?;
        let (notify_bar, notify_cap) = map_structure(device, virtio_cfg::NOTIFY, 2)?;
        let (config_bar, config_cap) = map_structure(device, virtio_cfg::DEVICE, net::config::LEN)?;
        device.enable_memory();
        let common = Common { bar: common_bar, base: u64::from(common_cap.offset) };
        // No DMA until both queues and the MAC check succeeded (whatever the firmware or a previous driver left), so
        // every failure before `enable_bus_master` below can free what it allocated.
        device.disable_bus_master();

        reset(&common).map_err(NetError::Init)?;
        let features = transport::negotiate(&common, SUPPORTED_FEATURES, REQUIRED_FEATURES).map_err(NetError::Init)?;
        transport::disable_config_msix(&common).map_err(NetError::Init)?;
        let rx = Vq::setup(&common, notify_bar, &notify_cap, net::RX_QUEUE)?;
        let tx = match Vq::setup(&common, notify_bar, &notify_cap, net::TX_QUEUE) {
            Ok(tx) => tx,
            Err(e) => {
                release(&common, device, [rx], false);
                return Err(e);
            }
        };
        let refill_batch = (usize::from(rx.ring.size()) / 4).max(1);
        let queues = QueuePair { rx, tx, refill_batch, broken: false, rx_starved: false, stats: NetStats::default() };
        // From here, `VirtioNet`'s drop resets the device and frees or leaks everything.
        let mut net = VirtioNet {
            pci: device,
            common,
            config: (config_bar, u64::from(config_cap.offset)),
            mac: [0; 6],
            features,
            queues: ManuallyDrop::new(queues),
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
        // SAFETY: from now on the device may DMA to every address it was given: the three rings of each queue (in
        // regions owned by `net.queues`) and the receive buffers about to be posted (lent with `into_raw` until their
        // completion), and read the transmit buffers (lent the same way). `bus_master` is set first, so every path
        // from here (errors included) ends in `Drop`, which frees that memory only after the device confirmed a reset
        // and otherwise leaks it. There is no IOMMU; nothing else was programmed into the device.
        net.bus_master = true;
        unsafe { device.enable_bus_master() };
        // Receive buffers before DRIVER_OK, published but not notified (no notification before DRIVER_OK).
        net.queues.post_rx()?;
        let _ = net.queues.rx.ring.publish();
        transport::driver_ok(&net.common).map_err(NetError::Init)?;
        net.queues.rx.kick();
        net.queues.stats.rx_notifies += 1;
        info!(
            "virtio-net {}: MAC {}, features {:#x}, queues {}+{}, {} receive buffers posted, up in {} us",
            device.bdf(),
            MacDisplay(net.mac),
            net.features,
            net.queues.rx.ring.size(),
            net.queues.tx.ring.size(),
            net.queues.rx.ring.outstanding(),
            (time::now() - start).as_micros()
        );
        Ok(net)
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// The negotiated features (`VERSION_1 | MAC`, plus `STATUS` if offered).
    pub fn features(&self) -> u64 {
        self.features
    }

    /// The PCI function.
    pub fn pci(&self) -> &'static pci::Device {
        self.pci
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

    /// The queue pair (the hot path).
    #[inline]
    pub fn queues(&mut self) -> &mut QueuePair {
        &mut self.queues
    }
}

impl Drop for VirtioNet {
    fn drop(&mut self) {
        // SAFETY: `queues` is taken once, here, and not used afterwards (`self` is being dropped).
        let queues = unsafe { ManuallyDrop::take(&mut self.queues) };
        release(&self.common, self.pci, [queues.rx, queues.tx], self.bus_master);
    }
}

/// Resets the device and clears bus mastering. Frees every lent buffer and ring if the reset completed or bus mastering
/// was never enabled (`bus_master` false: the device cannot have written them); otherwise leaks them (the device may
/// still write them).
fn release<const N: usize>(common: &Common, pci: &pci::Device, vqs: [Vq; N], bus_master: bool) {
    let reset_ok = reset(common).is_ok();
    // After a timeout too: stop new DMA even if the memory must stay leaked.
    pci.disable_bus_master();
    if reset_ok || !bus_master {
        vqs.into_iter().for_each(Vq::free);
    } else {
        warn!("virtio-net: the device did not complete its reset; leaking its rings and buffers");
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
