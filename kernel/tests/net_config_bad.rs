//! Expected-panic test (roadmap 4.3a): an invalid `opt/sifrdb/net` (a gateway outside our subnet; xtask passes it to
//! this binary only) stops the boot with the file, its text and the parser's reason. Body in
//! `support/net_config_check.rs`.

#![no_std]
#![no_main]

const MESSAGE: &str =
    "fw_cfg opt/sifrdb/net is `10.0.3.2/24 10.0.4.1`: the gateway must be another host address in our subnet";
const NAME: &str = "net_config_bad::an_invalid_net_file_stops_the_boot";

include!("support/net_config_check.rs");
