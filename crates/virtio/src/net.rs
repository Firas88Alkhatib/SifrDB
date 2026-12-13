//! virtio-net (virtio 1.2, 5.1): feature bits, the per-packet header, device configuration offsets and frame-length
//! rules for a driver that negotiates only `VERSION_1`, `MAC` and `STATUS` (no checksum offload, no GSO, no mergeable
//! receive buffers, no control queue): every frame is one buffer holding a 12-byte all-zero header and the frame.

use crate::feature;

/// virtio-net feature bits (5.1.3). Only `MAC` and `STATUS` are accepted; the others are listed so tests can check
/// they are refused.
pub mod net_feature {
    pub const CSUM: u64 = 1 << 0;
    pub const GUEST_CSUM: u64 = 1 << 1;
    pub const MTU: u64 = 1 << 3;
    pub const MAC: u64 = 1 << 5;
    pub const GUEST_TSO4: u64 = 1 << 7;
    pub const GUEST_TSO6: u64 = 1 << 8;
    pub const GUEST_ECN: u64 = 1 << 9;
    pub const GUEST_UFO: u64 = 1 << 10;
    pub const HOST_TSO4: u64 = 1 << 11;
    pub const HOST_TSO6: u64 = 1 << 12;
    pub const HOST_ECN: u64 = 1 << 13;
    pub const HOST_UFO: u64 = 1 << 14;
    pub const MRG_RXBUF: u64 = 1 << 15;
    pub const STATUS: u64 = 1 << 16;
    pub const CTRL_VQ: u64 = 1 << 17;
    pub const CTRL_RX: u64 = 1 << 18;
    pub const CTRL_VLAN: u64 = 1 << 19;
    pub const GUEST_ANNOUNCE: u64 = 1 << 21;
    pub const MQ: u64 = 1 << 22;
}

/// What the driver accepts if offered.
pub const SUPPORTED_FEATURES: u64 = feature::VERSION_1 | net_feature::MAC | net_feature::STATUS;
/// What the driver refuses to run without: a modern device with its own MAC address (a driver without `MAC` would have
/// to make one up).
pub const REQUIRED_FEATURES: u64 = feature::VERSION_1 | net_feature::MAC;

/// Queue indices: receive queue 0, transmit queue 0 (5.1.2; without `MQ` there is one pair).
pub const RX_QUEUE: u16 = 0;
pub const TX_QUEUE: u16 = 1;

/// `struct virtio_net_hdr` as laid out with `VERSION_1` (5.1.6: `num_buffers` is always present for modern devices).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetHdr {
    pub flags: u8,
    pub gso_type: u8,
    pub hdr_len: u16,
    pub gso_size: u16,
    pub csum_start: u16,
    pub csum_offset: u16,
    pub num_buffers: u16,
}

/// Bytes of [`NetHdr`]: a frame starts this far into its buffer, receive and transmit alike.
pub const NET_HDR_LEN: usize = 12;
const _: () = assert!(size_of::<NetHdr>() == NET_HDR_LEN);

/// Shortest Ethernet frame without the FCS: shorter frames are padded with zeros before sending (a runt may be dropped
/// by the peer; QEMU's slirp does).
pub const MIN_FRAME: usize = 60;
/// Longest frame without VLAN tag and FCS at MTU 1500: 14-byte header + 1500.
pub const MAX_FRAME: usize = 1514;
/// Smallest receive buffer the driver may post without `MRG_RXBUF` and GSO features: header + longest frame (5.1.6.3.1
/// asks for at least 1526 bytes).
pub const MIN_RX_BUFFER: usize = NET_HDR_LEN + MAX_FRAME;

/// Device configuration (5.1.4): `mac` at 0 (6 bytes, with `MAC`), `status` at 6 (le16, with `STATUS`).
pub mod config {
    pub const MAC: u16 = 0;
    pub const STATUS: u16 = 6;
    /// Bytes the driver reads: `mac` and `status`.
    pub const LEN: u32 = 8;
    /// `status` bit: the link is up.
    pub const S_LINK_UP: u16 = 1;
    /// `status` bit: the driver should announce itself (needs `GUEST_ANNOUNCE`).
    pub const S_ANNOUNCE: u16 = 2;
}

/// Bytes the driver gives the device for a transmit frame of `frame_len` bytes: header plus the frame padded to
/// [`MIN_FRAME`]. `None` if the frame is longer than [`MAX_FRAME`].
pub const fn tx_buffer_len(frame_len: usize) -> Option<usize> {
    if frame_len > MAX_FRAME {
        return None;
    }
    let padded = if frame_len < MIN_FRAME { MIN_FRAME } else { frame_len };
    Some(NET_HDR_LEN + padded)
}

/// Why a received buffer holds no usable frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxLenError {
    /// Shorter than the header.
    NoHeader,
    /// Longer than the buffer.
    Overflow,
}

/// Frame bytes in a receive buffer of `buf_len` bytes of which the device wrote `used_len` (header included).
pub const fn rx_frame_len(used_len: u32, buf_len: usize) -> Result<usize, RxLenError> {
    let used = used_len as usize;
    if used > buf_len {
        return Err(RxLenError::Overflow);
    }
    if used < NET_HDR_LEN {
        return Err(RxLenError::NoHeader);
    }
    Ok(used - NET_HDR_LEN)
}
