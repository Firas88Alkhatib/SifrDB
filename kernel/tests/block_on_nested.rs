//! Expected-panic test (roadmap 2.3): `reactor::block_on` from inside another `block_on` panics on the BSP. Body in
//! `support/block_on_reentry.rs` (shared with the other `block_on_*` tests).

#![no_std]
#![no_main]

const CASE: u8 = CASE_NESTED;
const NAME: &str = "block_on_nested::forbidden_block_on_panics";

include!("support/block_on_reentry.rs");
