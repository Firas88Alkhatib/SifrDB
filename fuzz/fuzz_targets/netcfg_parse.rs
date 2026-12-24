//! `netcfg::parse` on arbitrary text: an accepted configuration is usable (a host address, the gateway another host
//! of the subnet), its canonical form parses back to it, and ASCII whitespace around the text changes nothing.

#![no_main]

use std::net::Ipv4Addr;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let r = netcfg::parse(text);
    assert_eq!(netcfg::parse(&format!(" \t{text}\n ")), r);
    if let Ok(c) = r {
        assert!((1..=31).contains(&c.prefix));
        let mask = u32::MAX << (32 - c.prefix);
        let (ip, gw) = (u32::from_be_bytes(c.ip), u32::from_be_bytes(c.gateway));
        assert!(ip != gw && ip & mask == gw & mask, "{c:?}");
        let canonical = format!("{}/{} {}", Ipv4Addr::from(c.ip), c.prefix, Ipv4Addr::from(c.gateway));
        assert_eq!(netcfg::parse(&canonical), Ok(c));
    }
});
