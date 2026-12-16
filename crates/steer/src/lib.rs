//! Receive steering for SifrDB's per-core network stacks (roadmap 4.3b): every core runs its own smoltcp interface on
//! the same MAC and IPv4 address, each with its own virtio-net queue pair. The host's tap (Linux `tun` automq) picks
//! the receive queue of a flow from the queue the guest last transmitted that flow on, else from a hash we cannot
//! compute (seeded per boot), so the first segment of a connection, and any segment after the flow's entry expired
//! (idle), can land on a core that does not own the connection. A core's smoltcp that saw a segment of a connection it
//! does not have would answer with a reset, so every TCP segment must reach one fixed core: its **owner**, a fixed
//! function of the connection's addresses and ports ([`owner`]). The receiving core forwards misdirected frames to the
//! owner, which transmits on its own queue pair, and from then on tun steers the flow there.
//!
//! [`route`] decides per frame:
//!
//! - TCP over IPv4 (unfragmented, header complete): the owner of its flow ([`flow_hash`] of the 4-tuple, symmetric,
//!   then [`owner`]).
//! - ARP replies: every core ([`Route::Everyone`]). Each core resolves the gateway with its own ARP request, sent on
//!   its own queue, but the reply lands on whichever queue tun picks; delivering replies everywhere lets every core
//!   (and every later re-resolution after smoltcp's neighbor cache expires) learn the answer without waiting for an
//!   ARP timeout. smoltcp fills its cache from any reply addressed to our IP.
//! - Everything else (ARP requests, ICMP, IPv4 fragments, other protocols, runts): the receiving core
//!   ([`Route::Local`]); every core answers ARP requests and pings for the shared address alike, and smoltcp (built
//!   without IPv4 reassembly) drops fragments wherever they land.
//!
//! The hash is fixed (not seeded): a client could pick ports that all land on one core, but a client can load one core
//! anyway by opening connections; the point is only a stable, even spread.
//!
//! [`FrameQueue`] is the owner's queue of frames forwarded to it (filled by the mesh handler, drained by the stack),
//! owner-core only; [`encode`]/[`decode`] pack a forwarded frame (DMA buffer id, length) into one word.

#![no_std]

use core::cell::Cell;

/// Bytes of an Ethernet header without VLAN tag.
pub const ETH_HDR: usize = 14;
/// EtherTypes.
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
/// IPv4 protocol number of TCP.
pub const IPPROTO_TCP: u8 = 6;
/// ARP operation "reply".
pub const ARP_REPLY: u16 = 2;

/// What a received frame is, for steering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A TCP segment over IPv4 (unfragmented, ports present): its flow's [`flow_hash`].
    Tcp { hash: u32 },
    /// An ARP reply (any core may have asked).
    ArpReply,
    /// Anything else: handled where it arrived.
    Other,
}

/// Where a received frame goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// This core's stack.
    Local,
    /// Another core's stack (the flow's owner; never the receiving core itself).
    Core(usize),
    /// This core's stack and a copy to every other serving core.
    Everyone,
}

#[inline(always)]
fn be16(f: &[u8], at: usize) -> Option<u16> {
    match f.get(at..at + 2) {
        Some(&[a, b]) => Some(u16::from_be_bytes([a, b])),
        _ => None,
    }
}

#[inline(always)]
fn ip4(f: &[u8], at: usize) -> Option<[u8; 4]> {
    match f.get(at..at + 4) {
        Some(&[a, b, c, d]) => Some([a, b, c, d]),
        _ => None,
    }
}

/// Classifies an Ethernet frame (destination MAC first, no FCS). Never panics; a frame too short or malformed for its
/// type is [`Class::Other`].
///
/// IPv4 checks: version 4, header length ≥ 20 bytes and inside both the frame and the datagram's total length, not a
/// fragment (MF clear, offset 0), protocol TCP, and both ports inside the datagram. Checksums are not checked (the
/// owner's smoltcp does).
pub fn classify(frame: &[u8]) -> Class {
    match be16(frame, 12) {
        Some(ETHERTYPE_IPV4) => classify_ipv4(frame).unwrap_or(Class::Other),
        // ARP over Ethernet/IPv4: htype 1, ptype 0x0800, hlen 6, plen 4, then the operation.
        Some(ETHERTYPE_ARP)
            if frame.get(ETH_HDR..ETH_HDR + 6) == Some(&[0, 1, 0x08, 0x00, 6, 4])
                && be16(frame, ETH_HDR + 6) == Some(ARP_REPLY)
                // The whole packet (28 bytes): smoltcp drops a shorter one anyway.
                && frame.len() >= ETH_HDR + 28 =>
        {
            Class::ArpReply
        }
        _ => Class::Other,
    }
}

fn classify_ipv4(f: &[u8]) -> Option<Class> {
    let ip = f.get(ETH_HDR..)?;
    let ver_ihl = *ip.first()?;
    if ver_ihl >> 4 != 4 {
        return None;
    }
    let ihl = usize::from(ver_ihl & 0x0F) * 4;
    let total = usize::from(be16(ip, 2)?);
    if ihl < 20 || total < ihl || total > ip.len() {
        return None;
    }
    // Flags and fragment offset: MF (0x2000) or a nonzero offset (0x1FFF) mark a fragment.
    if be16(ip, 6)? & 0x3FFF != 0 {
        return None;
    }
    if *ip.get(9)? != IPPROTO_TCP || total < ihl + 4 {
        return None;
    }
    let src = ip4(ip, 12)?;
    let dst = ip4(ip, 16)?;
    let sport = be16(ip, ihl)?;
    let dport = be16(ip, ihl + 2)?;
    Some(Class::Tcp { hash: flow_hash((src, sport), (dst, dport)) })
}

/// murmur3's 64-bit finalizer: every input bit affects every output bit.
#[inline(always)]
const fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^ (k >> 33)
}

/// The hash of a TCP connection between endpoints `a` and `b` (address, port), the same for both directions
/// (symmetric: the endpoints are ordered first), fixed across boots.
#[inline]
pub fn flow_hash(a: ([u8; 4], u16), b: ([u8; 4], u16)) -> u32 {
    let ka = u64::from(u32::from_be_bytes(a.0)) << 16 | u64::from(a.1);
    let kb = u64::from(u32::from_be_bytes(b.0)) << 16 | u64::from(b.1);
    let (lo, hi) = if ka <= kb { (ka, kb) } else { (kb, ka) };
    (fmix64(lo ^ fmix64(hi)) >> 32) as u32
}

/// The core (`0..cores`) owning a flow of hash `hash`: the hash scaled to the range (Lemire's multiply-shift, as
/// Linux's `reciprocal_scale`), so no division. `cores` 0 is treated as 1.
#[inline]
pub const fn owner(hash: u32, cores: usize) -> usize {
    let n = if cores == 0 { 1 } else { cores as u64 };
    ((hash as u64 * n) >> 32) as usize
}

/// Where core `me` sends a frame it received, with `cores` cores serving (`0..cores`). One core (or none) serving:
/// always [`Route::Local`], without looking at the frame.
#[inline]
pub fn route(frame: &[u8], me: usize, cores: usize) -> Route {
    if cores <= 1 {
        return Route::Local;
    }
    match classify(frame) {
        Class::Tcp { hash } => match owner(hash, cores) {
            o if o == me => Route::Local,
            o => Route::Core(o),
        },
        Class::ArpReply => Route::Everyone,
        Class::Other => Route::Local,
    }
}

/// Longest frame length [`encode`] carries (16 bits).
pub const MAX_LEN: usize = u16::MAX as usize;

/// One forwarded frame as a word: the DMA buffer's id bits (high 32) and the frame length (low 16). `None` for a
/// length above [`MAX_LEN`].
#[inline]
pub const fn encode(buf_id: u32, len: usize) -> Option<u64> {
    if len > MAX_LEN {
        return None;
    }
    Some((buf_id as u64) << 32 | len as u64)
}

/// The (buffer id bits, length) of an [`encode`]d frame. Bits 16..32 must be clear (else `None`: not a word
/// `encode` made).
#[inline]
pub const fn decode(word: u64) -> Option<(u32, usize)> {
    if word & 0xFFFF_0000 != 0 {
        return None;
    }
    Some(((word >> 32) as u32, (word & 0xFFFF) as usize))
}

/// A bounded FIFO of words for one core (the frames forwarded to it): pushed by its mesh handler, popped by its stack,
/// both on that core and never nested, so plain `Cell`s; not `Sync`. `N` is a power of two.
pub struct FrameQueue<const N: usize> {
    items: [Cell<u64>; N],
    /// Free-running read and write positions.
    head: Cell<u32>,
    tail: Cell<u32>,
}

impl<const N: usize> Default for FrameQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FrameQueue<N> {
    const CHECK: () = assert!(N.is_power_of_two() && N <= 1 << 31, "FrameQueue: N must be a power of two");

    pub const fn new() -> FrameQueue<N> {
        let () = Self::CHECK;
        FrameQueue { items: [const { Cell::new(0) }; N], head: Cell::new(0), tail: Cell::new(0) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.tail.get().wrapping_sub(self.head.get()) as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.head.get() == self.tail.get()
    }

    pub const fn capacity(&self) -> usize {
        N
    }

    /// Appends `word`; hands it back if the queue is full.
    #[inline]
    pub fn push(&self, word: u64) -> Result<(), u64> {
        let tail = self.tail.get();
        if self.len() >= N {
            return Err(word);
        }
        self.items[tail as usize & (N - 1)].set(word);
        self.tail.set(tail.wrapping_add(1));
        Ok(())
    }

    /// Takes the oldest word.
    #[inline]
    pub fn pop(&self) -> Option<u64> {
        let head = self.head.get();
        if head == self.tail.get() {
            return None;
        }
        let word = self.items[head as usize & (N - 1)].get();
        self.head.set(head.wrapping_add(1));
        Some(word)
    }
}

#[cfg(test)]
mod tests;
