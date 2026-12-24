//! `steer::classify` and `route` on an arbitrary frame: a TCP flow hashes the same in both directions (source and
//! destination swapped), and a frame is never forwarded to its own core or past the last one.

#![no_main]

use libfuzzer_sys::fuzz_target;
use steer::{Class, Route, classify, route};

fuzz_target!(|frame: &[u8]| {
    let class = classify(frame);
    if let Class::Tcp { hash } = class {
        // classify checked that the addresses and both ports are in the frame.
        let ihl = usize::from(frame[14] & 0x0F) * 4;
        let mut back = frame.to_vec();
        let (ips, ports) = (14 + 12, 14 + ihl);
        for i in 0..4 {
            back.swap(ips + i, ips + 4 + i);
        }
        back.swap(ports, ports + 2);
        back.swap(ports + 1, ports + 3);
        assert_eq!(classify(&back), Class::Tcp { hash });
    }
    for cores in 0..=8 {
        for me in 0..cores.max(1) {
            match route(frame, me, cores) {
                Route::Core(o) => assert!(o != me && o < cores && class != Class::Other),
                Route::Everyone => assert!(cores > 1 && class == Class::ArpReply),
                Route::Local => {}
            }
        }
    }
});
