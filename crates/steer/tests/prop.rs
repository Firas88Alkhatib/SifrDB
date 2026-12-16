//! Properties: classification never panics and never reads past the frame on arbitrary bytes; the hash is symmetric;
//! a TCP frame's route is its owner's for every receiving core; the queue matches a `VecDeque` model.

use std::collections::VecDeque;

use proptest::prelude::*;
use steer::{Class, FrameQueue, Route, classify, flow_hash, owner, route};

fn tcp_frame(src: [u8; 4], sport: u16, dst: [u8; 4], dport: u16, payload: usize) -> Vec<u8> {
    let total = 40 + payload;
    let mut f = vec![0u8; 14 + total];
    f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    f[14] = 0x45;
    f[16..18].copy_from_slice(&(total as u16).to_be_bytes());
    f[23] = 6;
    f[26..30].copy_from_slice(&src);
    f[30..34].copy_from_slice(&dst);
    f[34..36].copy_from_slice(&sport.to_be_bytes());
    f[36..38].copy_from_slice(&dport.to_be_bytes());
    f
}

proptest! {
    #[test]
    fn classify_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..200), me in 0usize..8, n in 0usize..8) {
        let _ = classify(&bytes);
        let r = route(&bytes, me, n);
        if let Route::Core(o) = r {
            prop_assert!(o < n && o != me);
        }
        // Every prefix too (truncated frames).
        for len in 0..bytes.len().min(64) {
            let _ = classify(&bytes[..len]);
        }
    }

    #[test]
    fn ipv4_headers_with_random_fields_never_panic(
        ver_ihl in any::<u8>(), total in any::<u16>(), frag in any::<u16>(), proto in any::<u8>(),
        tail in proptest::collection::vec(any::<u8>(), 0..80),
    ) {
        let mut f = vec![0u8; 14];
        f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let mut ip = vec![ver_ihl, 0];
        ip.extend_from_slice(&total.to_be_bytes());
        ip.extend_from_slice(&[0, 0]);
        ip.extend_from_slice(&frag.to_be_bytes());
        ip.extend_from_slice(&[64, proto]);
        f.extend_from_slice(&ip);
        f.extend_from_slice(&tail);
        if let Class::Tcp { .. } = classify(&f) {
            prop_assert_eq!(ver_ihl >> 4, 4);
            prop_assert_eq!(proto, 6);
            prop_assert_eq!(frag & 0x3FFF, 0);
            prop_assert!(usize::from(total) <= f.len() - 14);
            prop_assert!(usize::from(ver_ihl & 15) * 4 + 4 <= usize::from(total));
        }
    }

    #[test]
    fn hash_is_symmetric(a in any::<[u8; 4]>(), ap in any::<u16>(), b in any::<[u8; 4]>(), bp in any::<u16>()) {
        prop_assert_eq!(flow_hash((a, ap), (b, bp)), flow_hash((b, bp), (a, ap)));
    }

    #[test]
    fn a_tcp_frame_goes_to_its_owner_from_every_core(
        src in any::<[u8; 4]>(), sport in any::<u16>(), dport in any::<u16>(), payload in 0usize..100, n in 2usize..17,
    ) {
        let us = [10, 0, 3, 2];
        let f = tcp_frame(src, sport, us, dport, payload);
        let o = owner(flow_hash((src, sport), (us, dport)), n);
        prop_assert!(o < n);
        prop_assert_eq!(classify(&f), Class::Tcp { hash: flow_hash((us, dport), (src, sport)) });
        for me in 0..n {
            prop_assert_eq!(route(&f, me, n), if me == o { Route::Local } else { Route::Core(o) });
        }
    }

    #[test]
    fn queue_matches_a_model(ops in proptest::collection::vec(any::<Option<u64>>(), 0..300)) {
        let q = FrameQueue::<8>::new();
        let mut model = VecDeque::new();
        for op in ops {
            match op {
                Some(w) => {
                    let r = q.push(w);
                    if model.len() < 8 {
                        prop_assert_eq!(r, Ok(()));
                        model.push_back(w);
                    } else {
                        prop_assert_eq!(r, Err(w));
                    }
                }
                None => prop_assert_eq!(q.pop(), model.pop_front()),
            }
            prop_assert_eq!(q.len(), model.len());
        }
    }
}

/// An Ethernet + IPv4 + TCP frame with `opts` 32-bit words of IP options.
fn tcp_frame_with_options(src: [u8; 4], sport: u16, dst: [u8; 4], dport: u16, opts: u8) -> Vec<u8> {
    let ihl = 20 + 4 * usize::from(opts);
    let total = ihl + 20;
    let mut f = vec![0u8; 14 + total];
    f[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    f[14] = 0x40 | (5 + opts);
    f[16..18].copy_from_slice(&(total as u16).to_be_bytes());
    f[23] = 6;
    f[26..30].copy_from_slice(&src);
    f[30..34].copy_from_slice(&dst);
    f[14 + ihl..16 + ihl].copy_from_slice(&sport.to_be_bytes());
    f[16 + ihl..18 + ihl].copy_from_slice(&dport.to_be_bytes());
    f
}

proptest! {
    /// The owner is `floor(hash · n / 2^32)`: in range, and monotone in the hash.
    #[test]
    fn owner_matches_the_scaling_model(h in any::<u32>(), n in 1usize..=4096) {
        let o = owner(h, n);
        prop_assert!(o < n);
        prop_assert_eq!(o as u128, (u128::from(h) * n as u128) >> 32);
        if h < u32::MAX {
            prop_assert!(owner(h + 1, n) >= o);
        }
    }

    /// Both directions of a connection go to the same core, whichever core receives them.
    #[test]
    fn both_directions_of_a_flow_have_one_owner(
        a in any::<[u8; 4]>(), ap in any::<u16>(), b in any::<[u8; 4]>(), bp in any::<u16>(), n in 2usize..17,
    ) {
        let there = tcp_frame(a, ap, b, bp, 0);
        let back = tcp_frame(b, bp, a, ap, 0);
        let (Class::Tcp { hash: h1 }, Class::Tcp { hash: h2 }) = (classify(&there), classify(&back)) else {
            return Err(TestCaseError::fail("a TCP frame was not classified as TCP"));
        };
        prop_assert_eq!(h1, h2);
        for me in 0..n {
            prop_assert_eq!(route(&there, me, n), route(&back, me, n));
        }
    }

    /// IP options move the ports: any IHL from 5 to 15 hashes the same flow, and every truncation before the end of
    /// the destination port is not TCP.
    #[test]
    fn ip_options_move_the_ports_and_truncations_are_not_tcp(
        src in any::<[u8; 4]>(), sport in any::<u16>(), dport in any::<u16>(), opts in 0u8..=10,
    ) {
        let us = [10, 0, 3, 2];
        let f = tcp_frame_with_options(src, sport, us, dport, opts);
        prop_assert_eq!(classify(&f), Class::Tcp { hash: flow_hash((src, sport), (us, dport)) });
        let ports_end = 14 + 20 + 4 * usize::from(opts) + 4;
        for len in 0..ports_end {
            prop_assert_eq!(classify(&f[..len]), Class::Other, "truncated to {}", len);
        }
    }

    #[test]
    fn encode_and_decode_round_trip(id in any::<u32>(), len in 0usize..=steer::MAX_LEN, junk in 1u64..=0xFFFF) {
        let w = steer::encode(id, len).unwrap();
        prop_assert_eq!(steer::decode(w), Some((id, len)));
        prop_assert_eq!(steer::decode(w | junk << 16), None);
        prop_assert_eq!(steer::encode(id, steer::MAX_LEN + 1 + len), None);
    }
}
