//! Unit tests: frame classification (well-formed and malformed frames), the hash's symmetry and spread, routing, the
//! word encoding and the queue.

extern crate std;

use std::vec::Vec;

use super::*;

const US: [u8; 4] = [10, 0, 3, 2];
const HOST: [u8; 4] = [10, 0, 3, 1];

/// An Ethernet + IPv4 + TCP frame (20-byte headers unless `ihl` says otherwise), `payload` bytes of data.
fn tcp(src: ([u8; 4], u16), dst: ([u8; 4], u16), ihl_words: u8, frag: u16, payload: usize) -> Vec<u8> {
    let ihl = usize::from(ihl_words) * 4;
    let total = ihl + 20 + payload;
    let mut f = std::vec![0u8; ETH_HDR + total];
    f[0..6].copy_from_slice(&[0x52, 0x54, 0, 0x12, 0x34, 0x56]);
    f[6..12].copy_from_slice(&[0x76, 0xf0, 0x46, 0x14, 0x10, 0xbf]);
    f[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
    let ip = &mut f[ETH_HDR..];
    ip[0] = 0x40 | ihl_words;
    ip[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    ip[6..8].copy_from_slice(&frag.to_be_bytes());
    ip[8] = 64;
    ip[9] = IPPROTO_TCP;
    ip[12..16].copy_from_slice(&src.0);
    ip[16..20].copy_from_slice(&dst.0);
    ip[ihl..ihl + 2].copy_from_slice(&src.1.to_be_bytes());
    ip[ihl + 2..ihl + 4].copy_from_slice(&dst.1.to_be_bytes());
    ip[ihl + 12] = 5 << 4;
    f
}

fn syn(sport: u16) -> Vec<u8> {
    tcp((HOST, sport), (US, 6379), 5, 0x4000, 0)
}

fn arp(op: u16) -> Vec<u8> {
    let mut f = std::vec![0u8; 60];
    f[0..6].fill(0xff);
    f[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
    f[14..20].copy_from_slice(&[0, 1, 0x08, 0x00, 6, 4]);
    f[20..22].copy_from_slice(&op.to_be_bytes());
    f
}

#[test]
fn a_tcp_segment_is_classified_by_its_flow() {
    let f = syn(40000);
    let expected = flow_hash((HOST, 40000), (US, 6379));
    assert_eq!(classify(&f), Class::Tcp { hash: expected });
    // The DF bit (0x4000) is not a fragment; options in the IP header move the ports.
    assert_eq!(classify(&tcp((HOST, 40000), (US, 6379), 0x8, 0, 3)), Class::Tcp { hash: expected });
    // Ethernet padding after a short datagram does not matter.
    let mut padded = syn(40000);
    padded.resize(60.max(padded.len()) + 6, 0);
    assert_eq!(classify(&padded), Class::Tcp { hash: expected });
}

#[test]
fn fragments_runts_and_malformed_headers_are_other() {
    assert_eq!(classify(&tcp((HOST, 1), (US, 2), 5, 0x2000, 0)), Class::Other, "MF set");
    assert_eq!(classify(&tcp((HOST, 1), (US, 2), 5, 0x0001, 0)), Class::Other, "offset 8");
    assert_eq!(classify(&tcp((HOST, 1), (US, 2), 5, 0x1FFF, 0)), Class::Other, "last offset");
    assert_eq!(classify(&tcp((HOST, 1), (US, 2), 4, 0, 0)), Class::Other, "IHL 4 (16 bytes)");
    let mut v6 = syn(1);
    v6[ETH_HDR] = 0x65;
    assert_eq!(classify(&v6), Class::Other, "version 6 in an IPv4 frame");
    let mut udp = syn(1);
    udp[ETH_HDR + 9] = 17;
    assert_eq!(classify(&udp), Class::Other, "UDP");
    let mut long = syn(1);
    long[ETH_HDR + 2..ETH_HDR + 4].copy_from_slice(&1000u16.to_be_bytes());
    assert_eq!(classify(&long), Class::Other, "total length past the frame");
    let mut short_total = syn(1);
    short_total[ETH_HDR + 2..ETH_HDR + 4].copy_from_slice(&23u16.to_be_bytes());
    assert_eq!(classify(&short_total), Class::Other, "total length cuts the ports");
    let mut below_ihl = syn(1);
    below_ihl[ETH_HDR + 2..ETH_HDR + 4].copy_from_slice(&19u16.to_be_bytes());
    assert_eq!(classify(&below_ihl), Class::Other, "total length below the header");
    let mut vlan = syn(1);
    vlan[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
    assert_eq!(classify(&vlan), Class::Other, "VLAN tags are not parsed");
    let f = syn(1);
    for len in 0..ETH_HDR + 24 {
        assert_eq!(classify(&f[..len]), Class::Other, "truncated to {len} bytes");
    }
    assert!(matches!(classify(&f[..ETH_HDR + 40]), Class::Tcp { .. }));
}

#[test]
fn only_complete_arp_replies_go_to_everyone() {
    assert_eq!(classify(&arp(ARP_REPLY)), Class::ArpReply);
    assert_eq!(classify(&arp(1)), Class::Other, "a request is answered where it lands");
    assert_eq!(classify(&arp(ARP_REPLY)[..ETH_HDR + 27]), Class::Other, "a truncated reply");
    let mut ipv6_arp = arp(ARP_REPLY);
    ipv6_arp[16..18].copy_from_slice(&0x86ddu16.to_be_bytes());
    assert_eq!(classify(&ipv6_arp), Class::Other, "not Ethernet/IPv4 ARP");
}

#[test]
fn the_flow_hash_is_symmetric_and_depends_on_every_field() {
    let a = ([192, 168, 1, 7], 51234);
    let b = (US, 6379);
    assert_eq!(flow_hash(a, b), flow_hash(b, a));
    let h = flow_hash(a, b);
    assert_ne!(h, flow_hash(([192, 168, 1, 8], 51234), b), "source address");
    assert_ne!(h, flow_hash(([192, 168, 1, 7], 51235), b), "source port");
    assert_ne!(h, flow_hash(a, ([10, 0, 3, 3], 6379)), "destination address");
    assert_ne!(h, flow_hash(a, (US, 6380)), "destination port");
    // Swapping a port between the endpoints is another flow.
    assert_ne!(flow_hash((HOST, 1), (US, 2)), flow_hash((HOST, 2), (US, 1)));
    // Fixed across builds and boots (not seeded); the value from an independent implementation (Python, murmur3's
    // fmix64 over the endpoints ordered as 48-bit address:port keys).
    assert_eq!(flow_hash((HOST, 40000), (US, 6379)), 0xeb46_1153);
}

/// A client's ephemeral ports spread evenly: over 4 cores, 4000 consecutive ports give each core 1000 ± 15 %.
#[test]
fn consecutive_client_ports_spread_evenly_over_the_cores() {
    for cores in [2, 3, 4, 8] {
        let mut counts = std::vec![0usize; cores];
        let n = 1000 * cores;
        for port in 32768..32768 + n as u16 {
            counts[owner(flow_hash((HOST, port), (US, 6379)), cores)] += 1;
        }
        for (core, &c) in counts.iter().enumerate() {
            assert!((850..=1150).contains(&c), "{cores} cores: core {core} owns {c} of {n} flows: {counts:?}");
        }
    }
}

#[test]
fn owner_scales_the_hash_into_range() {
    assert_eq!(owner(0, 4), 0);
    assert_eq!(owner(u32::MAX, 4), 3);
    assert_eq!(owner(0x4000_0000, 4), 1);
    assert_eq!(owner(0x3FFF_FFFF, 4), 0);
    assert_eq!(owner(u32::MAX, 1), 0);
    assert_eq!(owner(u32::MAX, 0), 0, "0 cores is one");
    assert_eq!(owner(u32::MAX, 256), 255);
}

#[test]
fn routes_send_tcp_to_its_owner_arp_replies_everywhere_and_the_rest_nowhere_else() {
    let cores = 4;
    let mut seen = [false; 4];
    for port in 40000..40100 {
        let f = syn(port);
        let o = owner(flow_hash((HOST, port), (US, 6379)), cores);
        seen[o] = true;
        for me in 0..cores {
            let expected = if o == me { Route::Local } else { Route::Core(o) };
            assert_eq!(route(&f, me, cores), expected);
        }
        assert_eq!(route(&f, 0, 1), Route::Local, "one core: never forwarded");
        assert_eq!(route(&f, 0, 0), Route::Local);
    }
    assert_eq!(seen, [true; 4], "100 flows did not reach every core");
    assert_eq!(route(&arp(ARP_REPLY), 2, cores), Route::Everyone);
    assert_eq!(route(&arp(ARP_REPLY), 0, 1), Route::Local);
    assert_eq!(route(&arp(1), 2, cores), Route::Local);
    assert_eq!(route(&[], 1, cores), Route::Local);
}

#[test]
fn words_carry_the_buffer_id_and_length() {
    let w = encode(0xDEAD_BEEF, 1514).unwrap();
    assert_eq!(decode(w), Some((0xDEAD_BEEF, 1514)));
    assert_eq!(decode(encode(0, 0).unwrap()), Some((0, 0)));
    assert_eq!(decode(encode(u32::MAX, MAX_LEN).unwrap()), Some((u32::MAX, MAX_LEN)));
    assert_eq!(encode(1, MAX_LEN + 1), None);
    assert_eq!(decode(1 << 16), None, "bits 16..32 set: not an encoded word");
}

#[test]
fn the_queue_is_a_bounded_fifo_across_wraps() {
    let q = FrameQueue::<4>::new();
    assert!(q.is_empty() && q.capacity() == 4 && q.pop().is_none());
    let mut next_in = 0u64;
    let mut next_out = 0u64;
    for round in 0..100 {
        let k = round % 5;
        for _ in 0..k {
            match q.push(next_in) {
                Ok(()) => next_in += 1,
                Err(w) => {
                    assert_eq!(w, next_in, "the refused word is handed back");
                    assert_eq!(q.len(), 4);
                }
            }
        }
        for _ in 0..(round % 3) {
            if let Some(w) = q.pop() {
                assert_eq!(w, next_out, "out of order");
                next_out += 1;
            }
        }
        assert_eq!(q.len() as u64, next_in - next_out);
    }
    while let Some(w) = q.pop() {
        assert_eq!(w, next_out);
        next_out += 1;
    }
    assert_eq!(next_out, next_in);
    assert!(next_in > 100);
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): parsing edge cases, owner bounds, queue position wrap.

#[test]
fn an_ip_header_with_the_largest_options_still_finds_the_ports() {
    // IHL 15: 60-byte header, 40 bytes of options; the ports are at 60.
    let f = tcp((HOST, 40000), (US, 6379), 15, 0, 0);
    assert_eq!(classify(&f), Class::Tcp { hash: flow_hash((HOST, 40000), (US, 6379)) });
    // Cut anywhere before the destination port's last byte: not TCP.
    for len in 0..ETH_HDR + 60 + 4 {
        assert_eq!(classify(&f[..len]), Class::Other, "IHL 15 truncated to {len} bytes");
    }
    // An IHL past the datagram's total length.
    let mut f = tcp((HOST, 1), (US, 2), 15, 0, 0);
    let total = 60u16 + 3;
    f[ETH_HDR + 2..ETH_HDR + 4].copy_from_slice(&total.to_be_bytes());
    assert_eq!(classify(&f), Class::Other, "the ports lie past the total length");
    // Exactly the ports and nothing of the TCP header after them is enough to steer (smoltcp then drops it).
    let mut f = tcp((HOST, 1), (US, 2), 5, 0, 0);
    f[ETH_HDR + 2..ETH_HDR + 4].copy_from_slice(&24u16.to_be_bytes());
    assert_eq!(classify(&f), Class::Tcp { hash: flow_hash((HOST, 1), (US, 2)) });
}

#[test]
fn ipv6_frames_reserved_and_df_flag_bits_and_other_protocols() {
    // An IPv6 EtherType, even with an IPv4-looking payload: not steered.
    let mut v6 = syn(1);
    v6[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
    assert_eq!(classify(&v6), Class::Other);
    // The reserved flag (0x8000) and DF (0x4000) are not fragment bits.
    let f = tcp((HOST, 5), (US, 6), 5, 0xC000, 0);
    assert_eq!(classify(&f), Class::Tcp { hash: flow_hash((HOST, 5), (US, 6)) });
    // Fragment offset 0 with MF clear but offset bits elsewhere: the lowest offset bit alone is a fragment.
    for frag in [0x0001u16, 0x0100, 0x1000, 0x2000, 0x3FFF, 0x6000] {
        let f = tcp((HOST, 5), (US, 6), 5, frag, 0);
        assert_eq!(classify(&f), Class::Other, "flags/offset {frag:#06x}");
        for me in 0..4 {
            assert_eq!(route(&f, me, 4), Route::Local, "a fragment left core {me}");
        }
    }
    for proto in [0u8, 1, 17, 41, 47, 132, 255] {
        let mut f = syn(1);
        f[ETH_HDR + 9] = proto;
        assert_eq!(classify(&f), Class::Other, "protocol {proto}");
        assert_eq!(route(&f, 3, 4), Route::Local);
    }
    // IPv4 version nibble with an IHL below 5 (and 0).
    for ihl in 0..5u8 {
        let mut f = syn(1);
        f[ETH_HDR] = 0x40 | ihl;
        assert_eq!(classify(&f), Class::Other, "IHL {ihl}");
    }
}

#[test]
fn arp_variants_other_than_an_ethernet_ipv4_reply_stay_local() {
    // Exactly 28 bytes of ARP after the Ethernet header (no padding) is a whole reply.
    assert_eq!(classify(&arp(ARP_REPLY)[..ETH_HDR + 28]), Class::ArpReply);
    for (at, value, what) in
        [(14, 1u8, "htype 0x0101"), (15, 6, "htype 6"), (17, 0x01, "ptype"), (18, 8, "hlen 8"), (19, 16, "plen 16")]
    {
        let mut f = arp(ARP_REPLY);
        f[at] = value;
        assert_eq!(classify(&f), Class::Other, "{what}");
        assert_eq!(route(&f, 1, 4), Route::Local, "{what}");
    }
    // RARP replies (op 4) and unknown operations.
    for op in [0u16, 3, 4, 0x0102] {
        assert_eq!(classify(&arp(op)), Class::Other, "op {op}");
    }
    // A reply truncated inside the operation field.
    for len in 0..=ETH_HDR + 8 {
        assert_eq!(classify(&arp(ARP_REPLY)[..len]), Class::Other, "{len} bytes");
    }
}

#[test]
fn the_owner_is_the_hash_scaled_and_never_out_of_range() {
    for cores in 1..=64usize {
        // The model: floor(hash · cores / 2^32), every core reached by a hash at its lower edge.
        for core in 0..cores {
            let lo = ((core as u64) << 32).div_ceil(cores as u64) as u32;
            assert_eq!(owner(lo, cores), core, "{cores} cores, lower edge of {core}");
            if lo > 0 {
                assert_eq!(owner(lo - 1, cores), core - 1, "{cores} cores, below the edge of {core}");
            }
        }
        assert_eq!(owner(u32::MAX, cores), cores - 1);
        assert_eq!(owner(0, cores), 0);
    }
    assert_eq!(owner(u32::MAX, usize::from(u16::MAX)), usize::from(u16::MAX) - 1);
}

/// The free-running positions are `u32`: the queue stays a bounded FIFO across their wrap at 2^32.
#[test]
fn the_queue_positions_wrap_at_u32_max() {
    let q = FrameQueue::<4>::new();
    q.head.set(u32::MAX - 1);
    q.tail.set(u32::MAX - 1);
    assert!(q.is_empty());
    for w in 0..4u64 {
        q.push(w).expect("room");
    }
    assert_eq!(q.tail.get(), 2, "the tail did not wrap");
    assert_eq!(q.len(), 4);
    assert_eq!(q.push(9), Err(9), "a full queue across the wrap took a fifth word");
    for w in 0..4u64 {
        assert_eq!(q.pop(), Some(w));
    }
    assert_eq!(q.pop(), None);
    assert!(q.is_empty() && q.head.get() == 2);
}
