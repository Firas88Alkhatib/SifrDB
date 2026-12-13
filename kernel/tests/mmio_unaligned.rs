//! Expected-panic test (roadmap 3.1): an unaligned `Mmio` read panics in the bounds check. Body in
//! `support/mmio_check.rs` (shared with `mmio_out_of_bounds.rs`).

#![no_std]
#![no_main]

const CASE: u8 = CASE_UNALIGNED;
const NAME: &str = "mmio_unaligned::unaligned_read_panics";

include!("support/mmio_check.rs");
