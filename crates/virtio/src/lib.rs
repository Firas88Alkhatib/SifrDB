//! Hardware-independent virtio logic for SifrDB's polled drivers (roadmap 4.1, ADR 0003): the modern virtio-pci
//! common configuration and the device initialization steps ([`transport`]), split virtqueues of single-descriptor
//! buffers ([`queue`]), a control queue with one two-descriptor command in flight ([`ctrl`]), and virtio-net's
//! header, feature bits, device configuration, queue indices and control commands ([`net`]).
//!
//! The kernel supplies the register access (a [`transport::CommonCfg`] over an uncached BAR mapping) and the DMA
//! memory (a zeroed block per queue); everything here is host-tested against fakes: a common configuration that
//! models the device's status and feature handshake, and a simulated device that consumes the available ring and
//! fills the used ring (out of order, past the 16-bit index wrap, with bogus ids and lengths), also from another
//! thread under miri.
//!
//! Sources: OASIS virtio 1.2 (2.1 status, 2.2 features, 2.7 split virtqueues, 3.1.1 driver init, 4.1.4 virtio-pci
//! capabilities, 5.1 network device); Linux `drivers/virtio/virtio_ring.c` (barriers: `virtio_wmb` before the
//! available index, `virtio_mb` before the notification check) and `virtio_pci_modern_dev.c` (64-bit fields written as
//! two 32-bit halves, low first).

#![no_std]

pub mod ctrl;
pub mod net;
pub mod queue;
pub mod transport;

#[cfg(test)]
mod tests;

/// Device status bits (virtio 1.2, 2.1).
pub mod status {
    /// The guest found the device.
    pub const ACKNOWLEDGE: u8 = 1;
    /// The guest has a driver for it.
    pub const DRIVER: u8 = 2;
    /// The driver is set up and ready to drive the device.
    pub const DRIVER_OK: u8 = 4;
    /// Feature negotiation is complete.
    pub const FEATURES_OK: u8 = 8;
    /// The device hit an error it cannot recover from without a reset.
    pub const DEVICE_NEEDS_RESET: u8 = 64;
    /// The driver gave up on the device.
    pub const FAILED: u8 = 128;
}

/// Device-independent feature bits (virtio 1.2, 6).
pub mod feature {
    /// Descriptors may point at indirect descriptor tables.
    pub const INDIRECT_DESC: u64 = 1 << 28;
    /// `used_event` / `avail_event` notification suppression.
    pub const EVENT_IDX: u64 = 1 << 29;
    /// Virtio 1.x (modern) device: required, legacy devices are not supported.
    pub const VERSION_1: u64 = 1 << 32;
    /// The device sits behind an IOMMU or uses platform-specific DMA translation.
    pub const ACCESS_PLATFORM: u64 = 1 << 33;
    /// Packed virtqueues.
    pub const RING_PACKED: u64 = 1 << 34;
    /// Buffers are used in the order they were made available.
    pub const IN_ORDER: u64 = 1 << 35;
}
