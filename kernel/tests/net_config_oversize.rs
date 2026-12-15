//! Expected-panic test (roadmap 4.3a): an `opt/sifrdb/net` longer than `MAX_NET_CONFIG_LEN` (64 bytes; xtask passes
//! an 84-byte one to this binary only) stops the boot in `fw_cfg::read_string`'s size check. Body in
//! `support/net_config_check.rs`.

#![no_std]
#![no_main]

const MESSAGE: &str = "fw_cfg opt/sifrdb/net is 84 bytes, max 64";
const NAME: &str = "net_config_oversize::an_oversized_net_file_stops_the_boot";

include!("support/net_config_check.rs");
