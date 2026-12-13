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
//! Capabilities: Ethernet, MTU 1514 (the frame without FCS, smoltcp's convention), checksums computed and checked in
//! software (`Both`: no `CSUM`/`GUEST_CSUM` negotiated), `max_burst_size` `None`: the receive ring holds 256 posted
//! buffers, more than the 45 full segments of a 64 KiB window, so smoltcp need not clamp its advertised window.

use alloc::boxed::Box;

use smoltcp::{
    phy::{self, Device, DeviceCapabilities, Medium},
    time::Instant,
};
use virtio_core::net::MAX_FRAME;

use crate::{
    drivers::virtio_net::{NetError, QueuePair, RxFrame, TxFrame, VirtioNet},
    memory::dma::DmaError,
};

/// Ethernet frame size smoltcp may build or receive (header included, no FCS).
pub const MTU: usize = MAX_FRAME;

/// Counters of the adapter (its owner core only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhyStats {
    /// Frames handed to smoltcp.
    pub rx_frames: u64,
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

/// A virtio-net device driven by smoltcp. Owns the device: dropping it resets the device (`VirtioNet`'s drop).
pub struct NetDevice {
    net: VirtioNet,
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
    pub fn new(net: VirtioNet) -> NetDevice {
        NetDevice {
            net,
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
        self.net.mac()
    }

    /// The device (configuration, its own counters).
    pub fn virtio(&mut self) -> &mut VirtioNet {
        &mut self.net
    }

    pub fn stats(&self) -> PhyStats {
        self.stats
    }

    /// The device fault that stopped the adapter (`Device`, then `Broken`), if any: drop the stack and start again.
    pub fn error(&self) -> Option<NetError> {
        self.error
    }

    #[inline]
    fn queues(&mut self) -> &mut QueuePair {
        self.net.queues()
    }

    /// Notes a queue pair error (the first one is kept).
    #[cold]
    fn fault(&mut self, e: NetError) {
        if self.error.is_none() {
            self.error = Some(e);
            error!("net: virtio-net queue pair failed: {e:?}");
        }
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
        let frame = match self.queues().receive() {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            Err(e) => {
                self.fault(e);
                return None;
            }
        };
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
