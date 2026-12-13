//! Expected-panic test (roadmap 3.1): an `Mmio` read one byte past the end of a BAR panics in the bounds check. Body in
//! `support/mmio_check.rs` (shared with `mmio_unaligned.rs`).

#![no_std]
#![no_main]

const CASE: u8 = CASE_OUT_OF_BOUNDS;
const NAME: &str = "mmio_out_of_bounds::read_past_the_bar_panics";

include!("support/mmio_check.rs");
