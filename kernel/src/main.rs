//! The bootable SifrDB kernel: boots, runs `init`, then serves the TCP echo server on port 7 (roadmap 4.2) on the boot
//! CPU for ever. Everything else lives in the library (`src/lib.rs`).

#![no_std]
#![no_main]

use bootloader_api::{BootInfo, entry_point};
use core::panic::PanicInfo;
use sifrdb_kernel::{BOOTLOADER_CONFIG, halt_loop, net, s_panic_println, s_println};

entry_point!(kernel_start, config = &BOOTLOADER_CONFIG);

fn kernel_start(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("{e}"));
    // Returns only if the network could not be brought up.
    let e = net::echo::serve_forever();
    s_println!("[ERROR] echo: not serving: {e:?}");
    halt_loop()
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    s_panic_println!("[PANIC] {}", info);
    halt_loop()
}
