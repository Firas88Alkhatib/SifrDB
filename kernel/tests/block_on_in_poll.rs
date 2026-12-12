//! Expected-panic test (roadmap 2.3): `reactor::block_on` from inside a mesh poll callback (where the reactor runs
//! message handlers) panics on the BSP. Body in `support/block_on_reentry.rs` (shared with the other `block_on_*`
//! tests).

#![no_std]
#![no_main]

const CASE: u8 = CASE_IN_POLL;
const NAME: &str = "block_on_in_poll::forbidden_block_on_panics";

include!("support/block_on_reentry.rs");
