//! virtio-net (virtio 1.2, 5.1): feature bits, the per-packet header, device configuration offsets and frame-length
//! rules for a driver that negotiates only `VERSION_1`, `MAC` and `STATUS` (no checksum offload, no GSO, no mergeable
//! receive buffers): every frame is one buffer holding a 12-byte all-zero header and the frame. A driver that wants
//! several queue pairs also takes `CTRL_VQ` and `MQ` when both are offered ([`accept_features`]); the queue indices
//! ([`rx_queue`], [`tx_queue`], [`ctrl_queue`]) and the one control command it sends ([`ctrl::mq_vq_pairs_set`])
//! are here too.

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

/// What the driver accepts if offered (one queue pair).
pub const SUPPORTED_FEATURES: u64 = feature::VERSION_1 | net_feature::MAC | net_feature::STATUS;
/// What a driver that wants several queue pairs accepts on top, both or neither: `MQ` needs `CTRL_VQ` (5.1.3.1: "The
/// device MUST NOT offer VIRTIO_NET_F_MQ without VIRTIO_NET_F_CTRL_VQ"; the pair count is set by a control command),
/// and the control queue alone is of no use to us.
pub const MQ_FEATURES: u64 = net_feature::CTRL_VQ | net_feature::MQ;

/// The features to accept from `offered`: those of [`SUPPORTED_FEATURES`] it has, plus [`MQ_FEATURES`] if
/// `multiqueue` is wanted and the device offers both (a device offering `MQ` without `CTRL_VQ` breaks 5.1.3.1: it gets
/// one queue pair). Pass the result as the `supported` mask of the negotiation.
pub const fn accept_features(offered: u64, multiqueue: bool) -> u64 {
    let mut supported = SUPPORTED_FEATURES;
    if multiqueue && offered & MQ_FEATURES == MQ_FEATURES {
        supported |= MQ_FEATURES;
    }
    offered & supported
}

/// Queue index of receive queue `pair` (5.1.2: receiveq1 is 0, receiveqN is 2(N-1)); `None` past the 16-bit index.
pub const fn rx_queue(pair: u16) -> Option<u16> {
    pair.checked_mul(2)
}

/// Queue index of transmit queue `pair` (5.1.2: transmitqN is 2(N-1)+1).
pub const fn tx_queue(pair: u16) -> Option<u16> {
    match pair.checked_mul(2) {
        Some(rx) => rx.checked_add(1),
        None => None,
    }
}

/// Queue index of the control queue with `MQ` negotiated: 2 × the device's `max_virtqueue_pairs` (5.1.2: "controlq
/// is 2N if VIRTIO_NET_F_MQ is negotiated, N being max_virtqueue_pairs"; not the number of pairs enabled). `None` for
/// a count the device may not report ([`valid_max_pairs`]) or an index past 16 bits (`0x8000` pairs).
pub const fn ctrl_queue(max_pairs: u16) -> Option<u16> {
    if !valid_max_pairs(max_pairs) {
        return None;
    }
    max_pairs.checked_mul(2)
}

/// Whether `max_virtqueue_pairs` is a value the device may report (5.1.4: between
/// [`ctrl::VQ_PAIRS_MIN`] and [`ctrl::VQ_PAIRS_MAX`]).
pub const fn valid_max_pairs(max_pairs: u16) -> bool {
    max_pairs >= ctrl::VQ_PAIRS_MIN && max_pairs <= ctrl::VQ_PAIRS_MAX
}

/// Queue pairs to set up: `wanted` (e.g. one per core) capped at the device's `max_pairs`, at least one. A device
/// without `MQ` has one pair (pass `max_pairs` 1).
pub const fn pairs_to_use(wanted: u16, max_pairs: u16) -> u16 {
    let n = if wanted < max_pairs { wanted } else { max_pairs };
    if n == 0 { 1 } else { n }
}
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

/// Device configuration (5.1.4): `mac` at 0 (6 bytes, with `MAC`), `status` at 6 (le16, with `STATUS`),
/// `max_virtqueue_pairs` at 8 (le16, with `MQ`).
pub mod config {
    pub const MAC: u16 = 0;
    pub const STATUS: u16 = 6;
    pub const MAX_VIRTQUEUE_PAIRS: u16 = 8;
    /// Bytes the driver reads: `mac` and `status`.
    pub const LEN: u32 = 8;
    /// Bytes the driver reads with `MQ`: `max_virtqueue_pairs` too.
    pub const LEN_MQ: u32 = 10;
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

/// The control virtqueue (5.1.6.5): a command is `class: u8, command: u8, command-specific-data`, which the device
/// reads, followed by `ack: u8`, which the device writes ([`ACK_OK`] or [`ACK_ERR`]), in separate descriptors of one
/// chain (QEMU refuses a command without both). Values from 5.1.6.5.4 and Linux `include/uapi/linux/virtio_net.h`.
pub mod ctrl {
    /// `VIRTIO_NET_OK`.
    pub const ACK_OK: u8 = 0;
    /// `VIRTIO_NET_ERR`.
    pub const ACK_ERR: u8 = 1;
    /// `VIRTIO_NET_CTRL_MQ`: the class of multiqueue commands.
    pub const CLASS_MQ: u8 = 4;
    /// `VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET`: data is `le16 virtqueue_pairs`.
    pub const MQ_VQ_PAIRS_SET: u8 = 0;
    /// `VIRTIO_NET_CTRL_MQ_VQ_PAIRS_MIN` / `_MAX`: the range of `virtqueue_pairs` and of `max_virtqueue_pairs`.
    pub const VQ_PAIRS_MIN: u16 = 1;
    pub const VQ_PAIRS_MAX: u16 = 0x8000;
    /// Bytes of a `VQ_PAIRS_SET` command (header and data, without the ack).
    pub const MQ_VQ_PAIRS_SET_LEN: usize = 4;

    /// The `VQ_PAIRS_SET` command for `pairs` queue pairs: `[CLASS_MQ, MQ_VQ_PAIRS_SET, pairs as le16]`. `None` outside
    /// `VQ_PAIRS_MIN..=VQ_PAIRS_MAX` (the device would answer `ACK_ERR`). The command needs DRIVER_OK (5.1.6.5.6.2: the
    /// driver "MUST NOT" send it before), and the device then steers only to receive queues below `pairs`.
    pub const fn mq_vq_pairs_set(pairs: u16) -> Option<[u8; MQ_VQ_PAIRS_SET_LEN]> {
        if pairs < VQ_PAIRS_MIN || pairs > VQ_PAIRS_MAX {
            return None;
        }
        let [lo, hi] = pairs.to_le_bytes();
        Some([CLASS_MQ, MQ_VQ_PAIRS_SET, lo, hi])
    }
}
