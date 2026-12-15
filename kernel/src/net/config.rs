//! The guest's IPv4 configuration: our address, the prefix length and the gateway (roadmap 4.3a).
//!
//! xtask passes it in the fw_cfg file [`NET_CONFIG_FILE`] when the VM is on a host tap device (`--net tap`:
//! `10.0.3.2/24 10.0.3.1`); without the file the guest is on QEMU's user network (slirp) and uses
//! [`NetConfig::SLIRP`] (10.0.2.15/24, gateway 10.0.2.2), so every test VM and `cargo xtask e2e` need nothing.
//!
//! The file's text is `<address>/<prefix> <gateway>`, parsed and checked by `crates/netcfg` (host-tested). A file
//! that is there but wrong stops the boot with a panic naming the file and the fault ([`from_fw_cfg`]) instead of
//! falling back to slirp's addresses: the file only comes from xtask (or a hand-written `-fw_cfg`), and on a tap link
//! slirp's addresses would give a server that looks up but that nobody can reach (`kernel/tests/net_config_bad.rs`).

pub use netcfg::{ConfigError, NetConfig, parse};

use crate::drivers::fw_cfg;

/// The fw_cfg file with the configuration (xtask's `qemu::NET_CONFIG_FW_CFG`; an xtask test checks they match).
pub const NET_CONFIG_FILE: &str = "opt/sifrdb/net";
/// Longest file accepted, in bytes (`255.255.255.254/31 255.255.255.253` is 34; room for spaces and a newline).
pub const MAX_NET_CONFIG_LEN: usize = 64;

/// The configuration in fw_cfg's [`NET_CONFIG_FILE`], or `None` if there is no such file (the caller then uses
/// [`NetConfig::SLIRP`]).
///
/// # Panics
///
/// If the file is there but is not a valid configuration (module docs: a clear stop at boot beats an unreachable
/// server), longer than [`MAX_NET_CONFIG_LEN`], or not UTF-8.
pub fn from_fw_cfg() -> Option<NetConfig> {
    let mut buf = [0; MAX_NET_CONFIG_LEN];
    let text = fw_cfg::read_string(NET_CONFIG_FILE, &mut buf)?;
    Some(parse(text).unwrap_or_else(|e| panic!("fw_cfg {NET_CONFIG_FILE} is `{text}`: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parser itself is tested on the host (`crates/netcfg`); here: slirp's defaults are the kernel's constants
    /// the tests use, and xtask's tap text parses.
    #[test_case]
    fn slirp_defaults_match_the_kernel_constants_and_the_tap_text_parses() {
        let slirp = NetConfig::SLIRP;
        assert_eq!((slirp.ip, slirp.prefix, slirp.gateway), (super::super::OUR_IP, 24, super::super::GATEWAY_IP));
        assert_eq!(
            parse("10.0.3.2/24 10.0.3.1"),
            Ok(NetConfig { ip: [10, 0, 3, 2], prefix: 24, gateway: [10, 0, 3, 1] })
        );
    }

    /// Test VMs get no net file from xtask: the normal boot then uses slirp's addresses, which the tests rely on.
    #[test_case]
    fn test_vms_have_no_net_file() {
        assert_eq!(from_fw_cfg(), None);
        assert!(fw_cfg::find(NET_CONFIG_FILE).is_none());
    }
}
