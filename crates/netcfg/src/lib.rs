//! The guest's IPv4 configuration (roadmap 4.3a): our address, the prefix length and the default gateway, parsed from
//! the text xtask passes in the fw_cfg file `opt/sifrdb/net` (`--net tap`: `10.0.3.2/24 10.0.3.1`). The kernel reads
//! the file (`kernel/src/net/config.rs`); without it the guest uses [`NetConfig::SLIRP`].
//!
//! The text is `<address>/<prefix> <gateway>`: dotted quads (no leading zeros, as `core::net::Ipv4Addr` parses them),
//! a decimal prefix length 1-31 without leading zeros, ASCII whitespace between the two words and around them, nothing
//! else. [`parse`] also checks that the configuration is usable: both addresses are host addresses (not unspecified,
//! loopback, multicast, limited broadcast, or the network or broadcast address of the subnet, except on a /31 where
//! both addresses are hosts, RFC 3021), the gateway is inside our subnet (smoltcp resolves it with ARP) and is not our
//! own address.
//!
//! `no_std`, no allocation, no `unsafe`.

#![no_std]

use core::{fmt, net::Ipv4Addr};

/// Our IPv4 address, prefix length and default gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetConfig {
    pub ip: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
}

impl NetConfig {
    /// QEMU's user network: slirp hands 10.0.2.15 to the first guest; 10.0.2.2 is its gateway (and the host).
    pub const SLIRP: NetConfig = NetConfig { ip: [10, 0, 2, 15], prefix: 24, gateway: [10, 0, 2, 2] };
}

/// `10.0.2.15/24, gateway 10.0.2.2` (for logs; [`parse`] reads `10.0.2.15/24 10.0.2.2`).
impl fmt::Display for NetConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}, gateway {}", Ipv4Addr::from(self.ip), self.prefix, Ipv4Addr::from(self.gateway))
    }
}

/// Why a configuration text was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// Not `<address>/<prefix> <gateway>` (a part missing, or more than two words).
    Format,
    /// The address or the gateway is not a dotted quad.
    BadAddress,
    /// The prefix length is not a number from 1 to 31 without leading zeros (32 leaves no room for a gateway).
    BadPrefix,
    /// Our address is not a host address (module docs).
    NotAHostAddress,
    /// The gateway is not a host address (module docs), is outside our subnet, or is our own address.
    BadGateway,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ConfigError::Format => "expected `<address>/<prefix> <gateway>`, e.g. `10.0.3.2/24 10.0.3.1`",
            ConfigError::BadAddress => "an address is not a dotted quad (e.g. 10.0.3.2)",
            ConfigError::BadPrefix => "the prefix length must be 1-31, without leading zeros",
            ConfigError::NotAHostAddress => "the address is not a host address of its subnet",
            ConfigError::BadGateway => "the gateway must be another host address in our subnet",
        })
    }
}

/// Parses `<address>/<prefix> <gateway>` and checks it is usable (module docs).
pub fn parse(text: &str) -> Result<NetConfig, ConfigError> {
    let mut words = text.split_ascii_whitespace();
    let (Some(cidr), Some(gateway), None) = (words.next(), words.next(), words.next()) else {
        return Err(ConfigError::Format);
    };
    let (ip, prefix) = cidr.split_once('/').ok_or(ConfigError::Format)?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| ConfigError::BadAddress)?;
    let gateway: Ipv4Addr = gateway.parse().map_err(|_| ConfigError::BadAddress)?;
    let prefix = parse_prefix(prefix).ok_or(ConfigError::BadPrefix)?;
    if !is_host(ip, prefix) {
        return Err(ConfigError::NotAHostAddress);
    }
    let mask = u32::MAX << (32 - prefix);
    if !is_host(gateway, prefix) || u32::from(gateway) & mask != u32::from(ip) & mask || gateway == ip {
        return Err(ConfigError::BadGateway);
    }
    Ok(NetConfig { ip: ip.octets(), prefix, gateway: gateway.octets() })
}

/// A prefix length 1-31: one or two ASCII digits, no leading zero (as the octets: `09` and `024` are refused alike;
/// `u8::from_str` would also take `+24` and `024`).
fn parse_prefix(text: &str) -> Option<u8> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > 2 || bytes[0] == b'0' || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value = bytes.iter().fold(0u8, |n, &d| n * 10 + (d - b'0'));
    (1..=31).contains(&value).then_some(value)
}

/// Whether `addr` can be a host's address on a subnet of `prefix` (1-31) bits.
fn is_host(addr: Ipv4Addr, prefix: u8) -> bool {
    let host = u32::from(addr) & (u32::MAX >> prefix);
    // On a /31 (RFC 3021) both addresses are hosts; otherwise the all-zeros and all-ones host parts are not.
    let subnet_edge = prefix < 31 && (host == 0 || host == u32::MAX >> prefix);
    !(addr.is_unspecified() || addr.is_loopback() || addr.is_multicast() || addr.is_broadcast() || subnet_edge)
}
