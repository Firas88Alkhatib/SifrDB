//! Modern virtio-pci transport (virtio 1.2, 4.1.4): the common configuration structure and the device initialization
//! steps of 3.1.1, written against [`CommonCfg`] (the kernel implements it over an uncached BAR mapping, the host
//! tests over a fake device).
//!
//! The order is the spec's: [`reset`] (write 0, wait until it reads 0), [`negotiate`] (ACKNOWLEDGE, DRIVER, features,
//! FEATURES_OK and its read-back), [`disable_config_msix`], per queue [`queue_size`] then [`enable_queue`] (addresses,
//! no MSI-X vector, or [`enable_queue_with_vector`]'s, `queue_enable = 1` last), the driver posts its receive
//! buffers, then [`driver_ok`]. No queue is notified before DRIVER_OK. Every step that fails after the reset sets
//! FAILED before returning its error (3.1.1: "the driver SHOULD set the FAILED status bit"); the caller then resets
//! the device before freeing its memory.

use core::mem::offset_of;

use crate::status;

/// Access to a device's common configuration structure (`struct virtio_pci_common_cfg`). Offsets are relative to the
/// structure; every field is accessed with its own width (4.1.3.1: "the driver MUST access each field using the
/// natural width").
pub trait CommonCfg {
    fn read_u8(&self, offset: u16) -> u8;
    fn read_u16(&self, offset: u16) -> u16;
    fn read_u32(&self, offset: u16) -> u32;
    fn write_u8(&self, offset: u16, value: u8);
    fn write_u16(&self, offset: u16, value: u16);
    fn write_u32(&self, offset: u16, value: u32);

    /// A 64-bit field as two 32-bit writes, low half first (Linux `vp_iowrite64_twopart`; 4.1.3.1 allows it).
    fn write_u64(&self, offset: u16, value: u64) {
        self.write_u32(offset, value as u32);
        self.write_u32(offset + 4, (value >> 32) as u32);
    }
}

/// `struct virtio_pci_common_cfg` (virtio 1.2, 4.1.4.3), little-endian on the bus (x86 is little-endian). Only its
/// offsets are used ([`common`]); the struct exists so the compiler computes them from the field list.
#[repr(C)]
pub struct CommonCfgLayout {
    pub device_feature_select: u32,
    pub device_feature: u32,
    pub driver_feature_select: u32,
    pub driver_feature: u32,
    pub config_msix_vector: u16,
    pub num_queues: u16,
    pub device_status: u8,
    pub config_generation: u8,
    pub queue_select: u16,
    pub queue_size: u16,
    pub queue_msix_vector: u16,
    pub queue_enable: u16,
    pub queue_notify_off: u16,
    pub queue_desc: u64,
    pub queue_driver: u64,
    pub queue_device: u64,
}

/// Byte offsets of the common configuration fields.
pub mod common {
    use super::{CommonCfgLayout, offset_of};

    pub const DEVICE_FEATURE_SELECT: u16 = offset_of!(CommonCfgLayout, device_feature_select) as u16;
    pub const DEVICE_FEATURE: u16 = offset_of!(CommonCfgLayout, device_feature) as u16;
    pub const DRIVER_FEATURE_SELECT: u16 = offset_of!(CommonCfgLayout, driver_feature_select) as u16;
    pub const DRIVER_FEATURE: u16 = offset_of!(CommonCfgLayout, driver_feature) as u16;
    pub const CONFIG_MSIX_VECTOR: u16 = offset_of!(CommonCfgLayout, config_msix_vector) as u16;
    pub const NUM_QUEUES: u16 = offset_of!(CommonCfgLayout, num_queues) as u16;
    pub const DEVICE_STATUS: u16 = offset_of!(CommonCfgLayout, device_status) as u16;
    pub const CONFIG_GENERATION: u16 = offset_of!(CommonCfgLayout, config_generation) as u16;
    pub const QUEUE_SELECT: u16 = offset_of!(CommonCfgLayout, queue_select) as u16;
    pub const QUEUE_SIZE: u16 = offset_of!(CommonCfgLayout, queue_size) as u16;
    pub const QUEUE_MSIX_VECTOR: u16 = offset_of!(CommonCfgLayout, queue_msix_vector) as u16;
    pub const QUEUE_ENABLE: u16 = offset_of!(CommonCfgLayout, queue_enable) as u16;
    pub const QUEUE_NOTIFY_OFF: u16 = offset_of!(CommonCfgLayout, queue_notify_off) as u16;
    pub const QUEUE_DESC: u16 = offset_of!(CommonCfgLayout, queue_desc) as u16;
    pub const QUEUE_DRIVER: u16 = offset_of!(CommonCfgLayout, queue_driver) as u16;
    pub const QUEUE_DEVICE: u16 = offset_of!(CommonCfgLayout, queue_device) as u16;
    /// Bytes of the structure: a common capability shorter than this is unusable.
    pub const LEN: u32 = size_of::<CommonCfgLayout>() as u32;
}

// The offsets as printed in virtio 1.2, 4.1.4.3 (and Linux `include/uapi/linux/virtio_pci.h`, `VIRTIO_PCI_COMMON_*`):
// an independent check of the struct above.
const _: () = {
    assert!(common::DEVICE_FEATURE_SELECT == 0x00 && common::DEVICE_FEATURE == 0x04);
    assert!(common::DRIVER_FEATURE_SELECT == 0x08 && common::DRIVER_FEATURE == 0x0C);
    assert!(common::CONFIG_MSIX_VECTOR == 0x10 && common::NUM_QUEUES == 0x12);
    assert!(common::DEVICE_STATUS == 0x14 && common::CONFIG_GENERATION == 0x15);
    assert!(common::QUEUE_SELECT == 0x16 && common::QUEUE_SIZE == 0x18 && common::QUEUE_MSIX_VECTOR == 0x1A);
    assert!(common::QUEUE_ENABLE == 0x1C && common::QUEUE_NOTIFY_OFF == 0x1E);
    assert!(common::QUEUE_DESC == 0x20 && common::QUEUE_DRIVER == 0x28 && common::QUEUE_DEVICE == 0x30);
    assert!(common::LEN == 0x38);
};

/// "No MSI-X vector" (4.1.4.3): what a polled driver writes to `config_msix_vector` and `queue_msix_vector`.
pub const NO_VECTOR: u16 = 0xFFFF;

/// Rounds of `config_generation` checks before [`read_config`] gives up.
pub const CONFIG_READ_TRIES: usize = 16;

/// Why a step of the initialization failed. Every variant but `ResetTimeout` and `ConfigUnstable` left the device
/// FAILED.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// The device status did not read back 0 after the reset write within the caller's wait.
    ResetTimeout,
    /// The device does not offer features the driver requires (the missing bits).
    MissingFeatures(u64),
    /// FEATURES_OK did not stick: the device refused the feature subset.
    FeaturesRejected,
    /// The queue does not exist (its `queue_size` reads 0).
    QueueMissing(u16),
    /// `queue_msix_vector` (`Some(queue)`) or `config_msix_vector` (`None`) did not read back what was written
    /// (or, for a queue given a vector, `NO_VECTOR`).
    MsixVector(Option<u16>),
    /// The status read back after DRIVER_OK has DEVICE_NEEDS_RESET or FAILED set, or lacks DRIVER_OK.
    DeviceError(u8),
    /// The device configuration kept changing (`config_generation`) over [`CONFIG_READ_TRIES`] reads.
    ConfigUnstable,
}

impl InitError {
    pub const fn as_str(self) -> &'static str {
        match self {
            InitError::ResetTimeout => "virtio: device reset did not complete",
            InitError::MissingFeatures(_) => "virtio: device lacks a required feature",
            InitError::FeaturesRejected => "virtio: device rejected the negotiated features",
            InitError::QueueMissing(_) => "virtio: queue does not exist",
            InitError::MsixVector(_) => "virtio: device kept an MSI-X vector",
            InitError::DeviceError(_) => "virtio: device reports an error after DRIVER_OK",
            InitError::ConfigUnstable => "virtio: device configuration kept changing",
        }
    }
}

/// The device status register.
pub fn device_status(cfg: &impl CommonCfg) -> u8 {
    cfg.read_u8(common::DEVICE_STATUS)
}

/// Sets FAILED (keeping the other bits): the driver gave up on the device.
pub fn fail(cfg: &impl CommonCfg) {
    let s = device_status(cfg);
    cfg.write_u8(common::DEVICE_STATUS, s | status::FAILED);
}

/// Resets the device: writes 0 to the status, then calls `wait` until the status reads 0 (4.1.4.3.2: "the driver
/// MUST wait for a read of device_status to return 0"). `wait` returns `false` once the caller's deadline passed.
/// After `Ok` the device no longer accesses the queues or buffers it was given.
pub fn reset(cfg: &impl CommonCfg, mut wait: impl FnMut() -> bool) -> Result<(), InitError> {
    cfg.write_u8(common::DEVICE_STATUS, 0);
    loop {
        if device_status(cfg) == 0 {
            return Ok(());
        }
        if !wait() {
            return Err(InitError::ResetTimeout);
        }
    }
}

/// The 64 feature bits the device offers (`device_feature_select` 0 and 1).
pub fn device_features(cfg: &impl CommonCfg) -> u64 {
    cfg.write_u32(common::DEVICE_FEATURE_SELECT, 0);
    let low = cfg.read_u32(common::DEVICE_FEATURE);
    cfg.write_u32(common::DEVICE_FEATURE_SELECT, 1);
    let high = cfg.read_u32(common::DEVICE_FEATURE);
    u64::from(high) << 32 | u64::from(low)
}

/// The features to accept: those the device offers among `supported`, or `MissingFeatures` if it lacks any of
/// `required` (which must be a subset of `supported`).
pub const fn select_features(offered: u64, supported: u64, required: u64) -> Result<u64, InitError> {
    let missing = required & !offered;
    if missing != 0 {
        return Err(InitError::MissingFeatures(missing));
    }
    Ok(offered & supported)
}

/// Steps 2–6 of 3.1.1 on a freshly reset device: ACKNOWLEDGE, DRIVER, reads the offered features, writes the accepted
/// subset ([`select_features`]), sets FEATURES_OK and reads it back. Returns the accepted features.
pub fn negotiate(cfg: &impl CommonCfg, supported: u64, required: u64) -> Result<u64, InitError> {
    negotiate_with(cfg, |offered| select_features(offered, supported, required))
}

/// [`negotiate`] with the accepted subset chosen by `select` from the offered features (e.g. features that only go
/// together, `net::accept_features`). `select`'s error leaves the device FAILED like `negotiate`'s.
pub fn negotiate_with(
    cfg: &impl CommonCfg,
    select: impl FnOnce(u64) -> Result<u64, InitError>,
) -> Result<u64, InitError> {
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE);
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE | status::DRIVER);
    let accepted = match select(device_features(cfg)) {
        Ok(accepted) => accepted,
        Err(e) => {
            fail(cfg);
            return Err(e);
        }
    };
    cfg.write_u32(common::DRIVER_FEATURE_SELECT, 0);
    cfg.write_u32(common::DRIVER_FEATURE, accepted as u32);
    cfg.write_u32(common::DRIVER_FEATURE_SELECT, 1);
    cfg.write_u32(common::DRIVER_FEATURE, (accepted >> 32) as u32);
    cfg.write_u8(common::DEVICE_STATUS, status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK);
    if device_status(cfg) & status::FEATURES_OK == 0 {
        fail(cfg);
        return Err(InitError::FeaturesRejected);
    }
    Ok(accepted)
}

/// Writes `NO_VECTOR` to `config_msix_vector` and checks it stuck (configuration changes raise no interrupt).
pub fn disable_config_msix(cfg: &impl CommonCfg) -> Result<(), InitError> {
    cfg.write_u16(common::CONFIG_MSIX_VECTOR, NO_VECTOR);
    if cfg.read_u16(common::CONFIG_MSIX_VECTOR) != NO_VECTOR {
        fail(cfg);
        return Err(InitError::MsixVector(None));
    }
    Ok(())
}

/// The largest power of two ≤ `n` (`n` > 0).
const fn floor_pow2(n: u16) -> u16 {
    1 << (15 - n.leading_zeros())
}

/// Selects queue `index` and returns the size to use: the device's maximum capped at `max`, rounded down to a power
/// of two (split virtqueues need one, 2.7). `QueueMissing` if the device has no such queue.
pub fn queue_size(cfg: &impl CommonCfg, index: u16, max: u16) -> Result<u16, InitError> {
    cfg.write_u16(common::QUEUE_SELECT, index);
    let device_max = cfg.read_u16(common::QUEUE_SIZE);
    if device_max == 0 || max == 0 {
        fail(cfg);
        return Err(InitError::QueueMissing(index));
    }
    Ok(floor_pow2(device_max.min(max)))
}

/// Physical addresses of a split virtqueue's three parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueAddrs {
    /// Descriptor table (16-byte aligned).
    pub desc: u64,
    /// Available ring, the "driver area" (2-byte aligned).
    pub driver: u64,
    /// Used ring, the "device area" (4-byte aligned).
    pub device: u64,
}

/// Configures queue `index` (after [`queue_size`]): size, ring addresses, no MSI-X vector (read back), then
/// `queue_enable = 1`, last (4.1.4.3.2). Returns the queue's `queue_notify_off`.
pub fn enable_queue(cfg: &impl CommonCfg, index: u16, size: u16, addrs: QueueAddrs) -> Result<u16, InitError> {
    enable_queue_with_vector(cfg, index, size, addrs, NO_VECTOR).map(|(notify_off, _)| notify_off)
}

/// [`enable_queue`] with MSI-X table entry `vector` for the queue's interrupts (MSI-X enabled in the PCI capability
/// first, as Linux does), or [`NO_VECTOR`]. Returns `queue_notify_off` and the vector the device took: `None` if it
/// read back `NO_VECTOR` (4.1.4.3: the device could not map it, e.g. past its table; the queue then works without
/// interrupts). A read-back of any other value is `MsixVector` (FAILED), as is anything but `NO_VECTOR` when
/// `NO_VECTOR` was written.
pub fn enable_queue_with_vector(
    cfg: &impl CommonCfg,
    index: u16,
    size: u16,
    addrs: QueueAddrs,
    vector: u16,
) -> Result<(u16, Option<u16>), InitError> {
    cfg.write_u16(common::QUEUE_SELECT, index);
    cfg.write_u16(common::QUEUE_SIZE, size);
    cfg.write_u64(common::QUEUE_DESC, addrs.desc);
    cfg.write_u64(common::QUEUE_DRIVER, addrs.driver);
    cfg.write_u64(common::QUEUE_DEVICE, addrs.device);
    cfg.write_u16(common::QUEUE_MSIX_VECTOR, vector);
    let taken = match cfg.read_u16(common::QUEUE_MSIX_VECTOR) {
        NO_VECTOR => None,
        v if v == vector => Some(v),
        _ => {
            fail(cfg);
            return Err(InitError::MsixVector(Some(index)));
        }
    };
    let notify_off = cfg.read_u16(common::QUEUE_NOTIFY_OFF);
    cfg.write_u16(common::QUEUE_ENABLE, 1);
    Ok((notify_off, taken))
}

/// Sets DRIVER_OK (step 8 of 3.1.1) and checks the status read back: DRIVER_OK set, neither DEVICE_NEEDS_RESET nor
/// FAILED.
pub fn driver_ok(cfg: &impl CommonCfg) -> Result<(), InitError> {
    let s = device_status(cfg);
    cfg.write_u8(common::DEVICE_STATUS, s | status::DRIVER_OK);
    let after = device_status(cfg);
    if after & (status::DEVICE_NEEDS_RESET | status::FAILED) != 0 || after & status::DRIVER_OK == 0 {
        fail(cfg);
        return Err(InitError::DeviceError(after));
    }
    Ok(())
}

/// Reads device-specific configuration consistently (4.1.4.3.1 / 2.5.1): `read` runs between two reads of
/// `config_generation` until both agree, at most [`CONFIG_READ_TRIES`] times.
pub fn read_config<T>(cfg: &impl CommonCfg, mut read: impl FnMut() -> T) -> Result<T, InitError> {
    for _ in 0..CONFIG_READ_TRIES {
        let before = cfg.read_u8(common::CONFIG_GENERATION);
        let value = read();
        if cfg.read_u8(common::CONFIG_GENERATION) == before {
            return Ok(value);
        }
    }
    Err(InitError::ConfigUnstable)
}

/// Offset in the notify capability's BAR of queue notification register for `queue_notify_off`: `cap_offset +
/// queue_notify_off · multiplier` (4.1.4.4; the multiplier may be 0, all queues then share one register). `None` if
/// the 2-byte register does not lie inside the capability's `cap_length` bytes, or the sum overflows.
pub const fn notify_offset(cap_offset: u32, cap_length: u32, multiplier: u32, queue_notify_off: u16) -> Option<u64> {
    let rel = queue_notify_off as u64 * multiplier as u64;
    if rel + 2 > cap_length as u64 {
        return None;
    }
    Some(cap_offset as u64 + rel)
}
