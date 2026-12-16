//! The smoltcp [`Device`] over a virtio-net [`QueuePair`] (roadmap 4.2), zero copy in both directions:
//!
//! - Receive: [`RxToken`] owns the [`RxFrame`] (the `DmaBuf` the device wrote) and lends smoltcp the frame in place
//!   (after the 12-byte virtio-net header); dropping the token returns the buffer to its pool.
//! - Transmit: [`TxToken`] is handed out only while a transmit descriptor is free (`QueuePair::tx_free`); `consume`
//!   takes a [`TxFrame`] from this core's DMA pool, lets smoltcp write the frame into it and queues it (`send`).
//!   Nothing reaches the device until [`NetDevice::flush`], once per stack pass: one publish and at most one
//!   notification per batch.
//!
//! One token at a time borrows the device (`&mut`), so a reserved descriptor stays free until its token is consumed or
//! dropped. `receive` returns `None` unless a descriptor is free (smoltcp may answer the frame with the transmit token
//! it gets alongside).
//!
//! Receive steering (roadmap 4.3b, `steer` crate): with several serving cores (one queue pair each, the same address),
//! `receive` first hands smoltcp the frames other cores forwarded here (this core's `forward::Inbox`), then takes its
//! own queue's frames and sends each to the core that owns its flow (`forward::forward`, zero copy) unless that is
//! this core, at most [`FORWARD_BUDGET`] per pass; ARP replies are delivered here and copied to every other core.
//! With one serving core nothing is looked at.
//!
//! Capabilities: Ethernet, MTU 1514 (the frame without FCS, smoltcp's convention), checksums computed and checked in
//! software (`Both`: no `CSUM`/`GUEST_CSUM` negotiated), `max_burst_size` `None`: the receive ring holds 256 posted
//! buffers, more than the 45 full segments of a 64 KiB window, so smoltcp need not clamp its advertised window.

use alloc::boxed::Box;
use core::mem::ManuallyDrop;

use smoltcp::{
    phy::{self, Device, DeviceCapabilities, Medium},
    time::Instant,
};
use virtio_core::net::MAX_FRAME;

use steer::Route;

use super::forward::{self, Inbox};
use crate::{
    drivers::virtio_net::{NetError, QueuePair, RxFrame, TxFrame, VirtioNet},
    memory::dma::DmaError,
};

/// Ethernet frame size smoltcp may build or receive (header included, no FCS).
pub const MTU: usize = MAX_FRAME;
/// Most frames one pass forwards to other cores (the reactor's other inputs wait at most this long; the rest stay in
/// the queue for the next pass).
pub const FORWARD_BUDGET: usize = super::RX_BUDGET;

/// Counters of the adapter (its owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhyStats {
    /// Frames handed to smoltcp (from this core's queue or forwarded here).
    pub rx_frames: u64,
    /// Of those, frames other cores forwarded here (receive steering).
    pub rx_forwarded_in: u64,
    /// TCP frames from this core's queue sent to the core owning their flow (ARP copies not included).
    pub rx_steered_out: u64,
    /// Copies of ARP replies sent to the other serving cores.
    pub rx_copies_out: u64,
    /// `receive` found a frame waiting but no free transmit descriptor, and left the frame for a later pass.
    pub rx_held: u64,
    /// Frames queued for the device.
    pub tx_frames: u64,
    /// Frames smoltcp built that were dropped because this core's packet pool was empty (TCP retransmits them).
    pub tx_no_buffer: u64,
    /// Frames dropped for another reason: no DMA pool on this core yet (`Dma(NotReady)`, a setup bug), a frame
    /// longer than `MTU` (a bug), or a full ring despite the token (`TxFull`, transient).
    pub tx_dropped: u64,
    /// `flush` calls that published something, and the notifications they sent.
    pub flushes: u64,
    pub tx_notifies: u64,
}

/// What the test tap saw (`cfg(test)` only).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Rx,
    Tx,
}

/// A virtio-net queue pair driven by smoltcp. The adapter that brought the device up owns it too: dropping it gives the
/// pair back and resets the device (`VirtioNet`'s drop).
pub struct NetDevice {
    pair: ManuallyDrop<QueuePair>,
    /// The device, if this adapter owns it (`new`); `None` for a pair another core's device lent (`with_pair`).
    net: Option<VirtioNet>,
    mac: [u8; 6],
    /// Receive steering: this core's index among the serving cores (its pair's index), and how many serve.
    me: usize,
    cores: usize,
    /// This core's inbox of forwarded frames, if this device registered it (the first device on the core does).
    inbox: Option<*mut Inbox>,
    /// Frames forwarded in this pass (`FORWARD_BUDGET`; reset by `flush`).
    forwarded: usize,
    stats: PhyStats,
    /// Frames queued since the last `flush`.
    unflushed: usize,
    /// The first error of the queue pair (a device fault), kept for the owner: tokens cannot return errors.
    error: Option<NetError>,
    /// While `Some`: the IPv4 address whose ARP reply `receive` watches for (`announce`), and what it found.
    arp_watch: Option<[u8; 4]>,
    arp_seen: Option<[u8; 6]>,
    /// Where smoltcp writes a frame for which no transmit buffer was available (the frame is then dropped).
    scratch: Box<[u8; MTU]>,
    /// Test-only observer of every frame in either direction.
    #[cfg(test)]
    pub(crate) tap: Option<fn(Dir, &[u8])>,
}

impl NetDevice {
    /// The adapter over `net`'s pair 0, owning the device; steering over `net.pairs()` cores.
    ///
    /// # Panics
    ///
    /// If pair 0 was taken out of `net`.
    pub fn new(mut net: VirtioNet) -> NetDevice {
        let pair = net.take_pair(0).expect("net: the device's queue pair 0 was taken out");
        let (mac, cores) = (net.mac(), usize::from(net.pairs()));
        NetDevice::build(pair, mac, cores, Some(net))
    }

    /// The adapter over a pair another core's device lent (`VirtioNet::take_pair`), with that device's MAC, steering
    /// over `cores` serving cores (pair `i` on core `i`). Dropping it leaks the pair's rings and buffers (the device
    /// lives elsewhere; module docs of `virtio_net`).
    pub fn with_pair(pair: QueuePair, mac: [u8; 6], cores: usize) -> NetDevice {
        NetDevice::build(pair, mac, cores, None)
    }

    fn build(pair: QueuePair, mac: [u8; 6], cores: usize, net: Option<VirtioNet>) -> NetDevice {
        NetDevice {
            me: usize::from(pair.index()),
            pair: ManuallyDrop::new(pair),
            net,
            mac,
            cores: cores.max(1),
            inbox: Inbox::register(),
            forwarded: 0,
            stats: PhyStats::default(),
            unflushed: 0,
            error: None,
            arp_watch: None,
            arp_seen: None,
            scratch: super::zeroed_array(),
            #[cfg(test)]
            tap: None,
        }
    }

    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// The device, if this adapter owns it (configuration, its own counters).
    pub fn virtio(&mut self) -> Option<&mut VirtioNet> {
        self.net.as_mut()
    }

    /// The queue pair.
    #[inline]
    pub fn queues(&mut self) -> &mut QueuePair {
        &mut self.pair
    }

    /// (this core's index, serving cores) for receive steering.
    pub fn steering(&self) -> (usize, usize) {
        (self.me, self.cores)
    }

    /// Test hook: steer as core `me` of `cores` (a single-queue device then forwards what other cores own).
    #[cfg(test)]
    pub(crate) fn set_steering(&mut self, me: usize, cores: usize) {
        self.me = me;
        self.cores = cores.max(1);
    }

    /// Frames waiting in this core's inbox, if this device has it (tests, diagnostics).
    pub fn forwarded_waiting(&self) -> Option<usize> {
        // SAFETY: registered by this device on this core, valid until its drop; shared access only (`forward`).
        self.inbox.map(|inbox| unsafe { &*inbox }.len())
    }

    pub fn stats(&self) -> PhyStats {
        self.stats
    }

    /// The device fault that stopped the adapter (`Device`, then `Broken`), if any: drop the stack and start again.
    pub fn error(&self) -> Option<NetError> {
        self.error
    }

    /// Notes a queue pair error (the first one is kept).
    #[cold]
    fn fault(&mut self, e: NetError) {
        if self.error.is_none() {
            self.error = Some(e);
            error!("net: virtio-net queue pair failed: {e:?}");
        }
    }

    /// Frames this pass forwarded to the cores owning their flows (reset by `flush`).
    #[inline]
    pub fn forwarded_in_pass(&self) -> usize {
        self.forwarded
    }

    /// Before this core sleeps (ADR 0009): arms the receive queue's interrupt (`QueuePair::arm_rx_interrupt`).
    /// `false` if it cannot (no vector, a faulted pair): keep polling.
    pub fn arm_interrupt(&mut self) -> bool {
        self.error.is_none() && self.pair.arm_rx_interrupt()
    }

    /// The sleep re-check after `arm_interrupt`: a frame in the receive queue, or one forwarded here not yet taken.
    pub fn interrupt_pending(&self) -> bool {
        self.pair.rx_pending() || self.forwarded_waiting().is_some_and(|n| n != 0)
    }

    /// After the sleep: the receive queue's interrupt suppressed again.
    pub fn disarm_interrupt(&mut self) {
        self.pair.disarm_rx_interrupt();
    }

    /// Whether a transmit descriptor is free (taking back completed ones if none is).
    #[inline]
    fn tx_room(&mut self) -> bool {
        match self.queues().tx_free() {
            Ok(n) => n > 0,
            Err(e) => {
                self.fault(e);
                false
            }
        }
    }

    /// Publishes the frames queued since the last flush (one index store, at most one notification) and returns
    /// completed transmit buffers to the pool. Called once at the end of every stack pass.
    #[inline]
    pub fn flush(&mut self) {
        self.forwarded = 0;
        if self.unflushed == 0 {
            return;
        }
        self.unflushed = 0;
        match self.queues().flush() {
            Ok(notified) => {
                self.stats.flushes += 1;
                self.stats.tx_notifies += u64::from(notified);
            }
            Err(e) => self.fault(e),
        }
    }

    /// Sends an ARP request "who has `target`? tell `ours`" from this device's MAC to broadcast, straight to the
    /// device (flushed at once), and watches received frames for the answer (`arp_reply`). The peer learns our MAC
    /// from the request (QEMU's slirp does), and smoltcp fills its neighbor cache from the reply.
    pub fn announce(&mut self, ours: [u8; 4], target: [u8; 4]) -> Result<(), NetError> {
        let mac = self.mac();
        let mut frame = TxFrame::new(ARP_LEN)?;
        write_arp_request(frame.frame_mut(), mac, ours, target);
        #[cfg(test)]
        if let Some(tap) = self.tap {
            tap(Dir::Tx, frame.frame());
        }
        self.queues().send(frame).map_err(|e| e.error)?;
        self.stats.tx_frames += 1;
        self.unflushed += 1;
        self.flush();
        self.arp_watch = Some(target);
        self.arp_seen = None;
        Ok(())
    }

    /// The MAC address of the last `announce` target, once its ARP reply arrived.
    pub fn arp_reply(&self) -> Option<[u8; 6]> {
        self.arp_seen
    }

    /// Stops watching for the `announce` reply (no reply came in time): later frames skip the check.
    pub fn stop_arp_watch(&mut self) {
        self.arp_watch = None;
    }

    /// The address whose ARP reply `receive` still watches for (tests).
    #[cfg(test)]
    pub(crate) fn arp_watch(&self) -> Option<[u8; 4]> {
        self.arp_watch
    }

    /// Off the hot path: checks `frame` for the ARP reply `announce` waits for.
    #[cold]
    fn watch_arp(&mut self, target: [u8; 4], frame: &[u8]) {
        if let Some(mac) = arp_reply_from(frame, target, self.mac()) {
            self.arp_seen = Some(mac);
            self.arp_watch = None;
        }
    }
}

/// Bytes of an ARP request over Ethernet (padded to 60 by the driver).
const ARP_LEN: usize = 42;

/// An ARP request for `target` from `mac`/`ours`, to broadcast.
pub(super) fn write_arp_request(f: &mut [u8], mac: [u8; 6], ours: [u8; 4], target: [u8; 4]) {
    f[..6].fill(0xff);
    f[6..12].copy_from_slice(&mac);
    f[12..14].copy_from_slice(&[0x08, 0x06]);
    // Ethernet, IPv4, 6-byte and 4-byte addresses, request.
    f[14..22].copy_from_slice(&[0, 1, 0x08, 0x00, 6, 4, 0, 1]);
    f[22..28].copy_from_slice(&mac);
    f[28..32].copy_from_slice(&ours);
    f[32..38].fill(0);
    f[38..42].copy_from_slice(&target);
}

/// The sender's MAC if `f` is an ARP reply from `target` to `mac`.
pub(super) fn arp_reply_from(f: &[u8], target: [u8; 4], mac: [u8; 6]) -> Option<[u8; 6]> {
    if f.len() < ARP_LEN || f[12..14] != [0x08, 0x06] || f[14..22] != [0, 1, 0x08, 0x00, 6, 4, 0, 2] {
        return None;
    }
    (f[28..32] == target && f[32..38] == mac).then(|| f[22..28].try_into().unwrap_or([0; 6]))
}

impl NetDevice {
    /// The next frame for this core's smoltcp: one forwarded here first, else one from this core's queue that this
    /// core owns (module docs); misdirected ones go to their owner on the way.
    #[inline]
    fn next_frame(&mut self) -> Option<RxFrame> {
        if let Some(inbox) = self.inbox {
            // SAFETY: registered by this device on this core, valid until its drop; shared access only (`forward`).
            if let Some(frame) = unsafe { &*inbox }.pop() {
                self.stats.rx_forwarded_in += 1;
                return Some(frame);
            }
        }
        loop {
            let frame = match self.pair.receive() {
                Ok(Some(frame)) => frame,
                Ok(None) => return None,
                Err(e) => {
                    self.fault(e);
                    return None;
                }
            };
            if self.cores <= 1 {
                return Some(frame);
            }
            match steer::route(frame.frame(), self.me, self.cores) {
                Route::Local => return Some(frame),
                Route::Everyone => {
                    self.copy_to_others(&frame);
                    return Some(frame);
                }
                Route::Core(owner) => {
                    forward::forward(owner, frame);
                    self.stats.rx_steered_out += 1;
                    self.forwarded += 1;
                    if self.forwarded >= FORWARD_BUDGET {
                        return None;
                    }
                }
            }
        }
    }

    /// Sends a copy of `frame` to every other serving core (ARP replies: any core may have asked).
    #[cold]
    fn copy_to_others(&mut self, frame: &RxFrame) {
        for core in (0..self.cores).filter(|&c| c != self.me) {
            match RxFrame::copy_of(frame.frame()) {
                Ok(copy) => {
                    if forward::forward(core, copy) {
                        self.stats.rx_copies_out += 1;
                    }
                }
                Err(_) => forward::count_out_dropped(),
            }
        }
    }
}

impl Drop for NetDevice {
    fn drop(&mut self) {
        if let Some(inbox) = self.inbox.take() {
            // SAFETY: registered by this device (`build`) on this core (a `NetDevice` is used and dropped on the core
            // that made it: it is not `Send`), unregistered once; no reference into it is live.
            unsafe { forward::unregister(inbox) };
        }
        // SAFETY: taken once, here; `pair` is not used afterwards.
        let pair = unsafe { ManuallyDrop::take(&mut self.pair) };
        // A `QueuePair` has no `Drop`: one dropped here leaks its rings and lent buffers, which is what a pair whose
        // device may still be live needs.
        match self.net.as_mut() {
            // Back into the device, which `net`'s drop (after this) resets and frees. Refused only for another
            // device's pair (unreachable: `new` took it from `net`), which then leaks.
            Some(net) => {
                let _refused = net.return_pair(pair);
            }
            // The device lives elsewhere (`with_pair`).
            None => {
                let _leaked = pair;
            }
        }
    }
}

impl Device for NetDevice {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    #[inline]
    fn receive(&mut self, _: Instant) -> Option<(RxToken, TxToken<'_>)> {
        if self.error.is_some() {
            return None;
        }
        // Reserve the reply's descriptor first: a frame taken now must be answerable.
        if !self.tx_room() {
            // Only a counter: whether a frame is waiting is not checked (that would take it).
            self.stats.rx_held += 1;
            return None;
        }
        let frame = self.next_frame()?;
        self.stats.rx_frames += 1;
        if let Some(target) = self.arp_watch {
            self.watch_arp(target, frame.frame());
        }
        #[cfg(test)]
        if let Some(tap) = self.tap {
            tap(Dir::Rx, frame.frame());
        }
        Some((RxToken { frame }, TxToken { dev: self }))
    }

    #[inline]
    fn transmit(&mut self, _: Instant) -> Option<TxToken<'_>> {
        if self.error.is_some() || !self.tx_room() {
            return None;
        }
        Some(TxToken { dev: self })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        capabilities()
    }
}

/// The adapter's capabilities (module docs).
pub fn capabilities() -> DeviceCapabilities {
    let mut caps = DeviceCapabilities::default();
    caps.medium = Medium::Ethernet;
    caps.max_transmission_unit = MTU;
    caps.max_burst_size = None;
    // `ChecksumCapabilities::default()` is `Both` for IPv4, TCP, UDP and ICMP: computed on transmit, checked on
    // receive.
    caps.checksum = phy::ChecksumCapabilities::default();
    caps
}

/// A received frame lent to smoltcp; owns its DMA buffer.
pub struct RxToken {
    frame: RxFrame,
}

#[cfg(test)]
impl RxToken {
    /// The frame the token holds (tests: it is lent in place).
    pub(crate) fn frame(&self) -> &RxFrame {
        &self.frame
    }
}

impl phy::RxToken for RxToken {
    #[inline]
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.frame.frame())
    }
}

/// The right to queue one frame: a transmit descriptor was free when it was made, and the `&mut` borrow keeps it so.
pub struct TxToken<'a> {
    dev: &'a mut NetDevice,
}

#[cfg(test)]
impl<'a> TxToken<'a> {
    /// A token without the free-descriptor check (tests: the `TxFull` path inside `consume`).
    pub(crate) fn unchecked(dev: &'a mut NetDevice) -> TxToken<'a> {
        TxToken { dev }
    }
}

impl phy::TxToken for TxToken<'_> {
    #[inline]
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let dev = self.dev;
        // A frame above the MTU (smoltcp never builds one) fails `TxFrame::new` with `FrameTooLong` and is dropped and
        // counted (`tx_dropped`); no assert, so the tests can check that path in debug builds too.
        let mut frame = match TxFrame::new(len) {
            Ok(frame) => frame,
            Err(e) => return dev.drop_frame(len, e, f),
        };
        let result = f(frame.frame_mut());
        #[cfg(test)]
        if let Some(tap) = dev.tap {
            tap(Dir::Tx, frame.frame());
        }
        match dev.queues().send(frame) {
            Ok(()) => {
                dev.stats.tx_frames += 1;
                dev.unflushed += 1;
            }
            // The token held a free descriptor, so `TxFull` should not happen; if it does, the frame is dropped like
            // one without a buffer (TCP retransmits it) and the device stays usable.
            Err(e) if e.error == NetError::TxFull => dev.stats.tx_dropped += 1,
            // `Broken` or a device error: the pair is unusable.
            Err(e) => dev.fault(e.error),
        }
        result
    }
}

impl NetDevice {
    /// No transmit buffer (`error`): smoltcp still writes its frame (the closure must run), into `scratch`, and it is
    /// dropped.
    #[cold]
    fn drop_frame<R, F: FnOnce(&mut [u8]) -> R>(&mut self, len: usize, error: NetError, f: F) -> R {
        match error {
            NetError::Dma(DmaError::Exhausted | DmaError::OutOfMemory) => self.stats.tx_no_buffer += 1,
            _ => self.stats.tx_dropped += 1,
        }
        // smoltcp never asks for more than the MTU; `min` keeps the slice in bounds regardless.
        f(&mut self.scratch[..len.min(MTU)])
    }
}
