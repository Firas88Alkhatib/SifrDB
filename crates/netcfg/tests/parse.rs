//! `netcfg::parse`: accepted texts, every refusal, and a property check against an independent model of the rules.

use std::net::Ipv4Addr;

use netcfg::{ConfigError, NetConfig, parse};
use proptest::prelude::*;

const fn config(ip: [u8; 4], prefix: u8, gateway: [u8; 4]) -> NetConfig {
    NetConfig { ip, prefix, gateway }
}

#[test]
fn parses_address_prefix_and_gateway() {
    assert_eq!(parse("10.0.3.2/24 10.0.3.1"), Ok(config([10, 0, 3, 2], 24, [10, 0, 3, 1])));
    // Any ASCII whitespace around and between the words (a file written with a newline).
    assert_eq!(parse("  10.0.3.2/24\t 10.0.3.1\n"), Ok(config([10, 0, 3, 2], 24, [10, 0, 3, 1])));
    assert_eq!(parse("192.168.1.10/16 192.168.200.1"), Ok(config([192, 168, 1, 10], 16, [192, 168, 200, 1])));
    assert_eq!(parse("10.1.2.3/8 10.255.255.254"), Ok(config([10, 1, 2, 3], 8, [10, 255, 255, 254])));
    // A /31 point-to-point link: both addresses are hosts.
    assert_eq!(parse("10.0.0.0/31 10.0.0.1"), Ok(config([10, 0, 0, 0], 31, [10, 0, 0, 1])));
    assert_eq!(parse("10.0.0.1/1 10.0.0.2"), Ok(config([10, 0, 0, 1], 1, [10, 0, 0, 2])));
    assert_eq!(parse("10.0.3.2/9 10.0.3.1"), Ok(config([10, 0, 3, 2], 9, [10, 0, 3, 1])));
    // slirp's defaults pass their own checks.
    assert_eq!(parse("10.0.2.15/24 10.0.2.2"), Ok(NetConfig::SLIRP));
}

#[test]
fn refuses_malformed_text() {
    for text in ["", " ", "10.0.3.2/24", "10.0.3.2 10.0.3.1", "10.0.3.2/24 10.0.3.1 x", "10.0.3.2/24,10.0.3.1"] {
        assert_eq!(parse(text), Err(ConfigError::Format), "{text:?}");
    }
    for text in [
        "10.0.3/24 10.0.3.1",
        "10.0.3.2/24 gw",
        "10.0.3.256/24 10.0.3.1",
        "a.b.c.d/24 10.0.3.1",
        "010.0.3.2/24 10.0.3.1",
        "10.0.3.2/24 10.0.3.01",
    ] {
        assert_eq!(parse(text), Err(ConfigError::BadAddress), "{text:?}");
    }
    for text in [
        "10.0.3.2/ 10.0.3.1",
        "10.0.3.2/0 10.0.3.1",
        "10.0.3.2/32 10.0.3.1",
        "10.0.3.2/+24 10.0.3.1",
        "10.0.3.2/x 10.0.3.1",
        "10.0.3.2/024 10.0.3.1",
        "10.0.3.2/09 10.0.3.1",
        "10.0.3.2/00 10.0.3.1",
        "10.0.3.2/33 10.0.3.1",
        "10.0.3.2/99 10.0.3.1",
        "10.0.3.2/24/1 10.0.3.1",
        "10.0.3.2/-1 10.0.3.1",
    ] {
        assert_eq!(parse(text), Err(ConfigError::BadPrefix), "{text:?}");
    }
}

#[test]
fn refuses_unusable_addresses() {
    for text in [
        "0.0.0.0/8 0.0.0.1",
        "127.0.0.1/8 127.0.0.2",
        "224.0.0.5/24 224.0.0.1",
        "255.255.255.255/31 255.255.255.254",
        "10.0.3.0/24 10.0.3.1",
        "10.0.3.255/24 10.0.3.1",
    ] {
        assert_eq!(parse(text), Err(ConfigError::NotAHostAddress), "{text:?}");
    }
    for text in [
        // Outside the subnet, our own address, the subnet's network and broadcast addresses.
        "10.0.3.2/24 10.0.4.1",
        "10.0.3.2/24 10.0.3.2",
        "10.0.3.2/24 10.0.3.0",
        "10.0.3.2/24 10.0.3.255",
        // Address classes, on a subnet wide enough to contain them.
        "126.0.0.1/1 127.0.0.1",
        "200.0.0.1/1 224.0.0.1",
        "200.0.0.1/1 255.255.255.255",
        "1.0.0.1/1 0.0.0.0",
        // Our own address on a /31 (where there is no network or broadcast address).
        "10.0.0.0/31 10.0.0.0",
    ] {
        assert_eq!(parse(text), Err(ConfigError::BadGateway), "{text:?}");
    }
    // The subnet's edge is exact: /25 splits 10.0.3.0/24 at .128.
    assert_eq!(parse("10.0.3.2/25 10.0.3.129"), Err(ConfigError::BadGateway));
    assert_eq!(parse("10.0.3.2/25 10.0.3.126"), Ok(config([10, 0, 3, 2], 25, [10, 0, 3, 126])));
}

#[test]
fn configs_and_errors_print() {
    assert_eq!(NetConfig::SLIRP.to_string(), "10.0.2.15/24, gateway 10.0.2.2");
    assert_eq!(parse("10.0.3.2/24 10.0.3.1").unwrap().to_string(), "10.0.3.2/24, gateway 10.0.3.1");
    for e in [
        ConfigError::Format,
        ConfigError::BadAddress,
        ConfigError::BadPrefix,
        ConfigError::NotAHostAddress,
        ConfigError::BadGateway,
    ] {
        assert!(!e.to_string().is_empty());
    }
}

/// The rules, written independently of the crate (u64 arithmetic on the subnet size, classes by first octet).
fn model(ip: u32, prefix: u8, gateway: u32) -> Result<(), ConfigError> {
    if !(1..=31).contains(&prefix) {
        return Err(ConfigError::BadPrefix);
    }
    let size = 1u64 << (32 - prefix);
    let host_ok = |a: u32| {
        let first = a >> 24;
        let class_ok = a != 0 && first != 127 && !(224..=239).contains(&first) && a != u32::MAX;
        let host = u64::from(a) % size;
        class_ok && (prefix == 31 || (host != 0 && host != size - 1))
    };
    if !host_ok(ip) {
        return Err(ConfigError::NotAHostAddress);
    }
    if !host_ok(gateway) || u64::from(ip) / size != u64::from(gateway) / size || ip == gateway {
        return Err(ConfigError::BadGateway);
    }
    Ok(())
}

fn text(ip: u32, prefix: u8, gateway: u32) -> String {
    format!("{}/{prefix} {}", Ipv4Addr::from(ip), Ipv4Addr::from(gateway))
}

proptest! {
    /// Any formatted triple parses exactly as the model says; an accepted one round-trips.
    #[test]
    fn parse_matches_the_model(ip in any::<u32>(), prefix in 0u8..=40, gateway in any::<u32>()) {
        let got = parse(&text(ip, prefix, gateway));
        prop_assert_eq!(got.map(|_| ()), model(ip, prefix, gateway));
        if let Ok(c) = got {
            prop_assert_eq!(c, config(ip.to_be_bytes(), prefix, gateway.to_be_bytes()));
        }
    }

    /// Valid configurations by construction (a gateway near ours in the same subnet) parse back to themselves.
    #[test]
    fn valid_configs_round_trip(ip in any::<u32>(), prefix in 1u8..=31, offset in 1u32..4) {
        let mask = u32::MAX << (32 - prefix);
        let gateway = (ip & mask) | (ip.wrapping_add(offset) & !mask);
        let expected = model(ip, prefix, gateway);
        let c = config(ip.to_be_bytes(), prefix, gateway.to_be_bytes());
        prop_assert_eq!(parse(&text(ip, prefix, gateway)), expected.map(|()| c));
        if expected.is_ok() {
            // Whitespace variants of the same text.
            let spaced = format!(" \t{}/{prefix}\n {}\n", Ipv4Addr::from(ip), Ipv4Addr::from(gateway));
            prop_assert_eq!(parse(&spaced), Ok(c));
        }
    }
}

/// The round-trip property is not vacuous: most constructed configurations are valid.
#[test]
fn constructed_configs_are_mostly_valid() {
    let valid = (0..1000u32)
        .filter(|i| {
            let ip = 0x0a00_0000 | i.wrapping_mul(2_654_435_761) >> 8;
            let prefix = 8 + (i % 23) as u8;
            let mask = u32::MAX << (32 - prefix);
            let gateway = (ip & mask) | (ip.wrapping_add(1) & !mask);
            parse(&text(ip, prefix, gateway)).is_ok()
        })
        .count();
    assert!(valid > 800, "{valid} of 1000");
}
