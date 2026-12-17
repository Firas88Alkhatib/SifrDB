//! Expected-panic test (roadmap 4.3c): `reactor::block_on` from inside a device's sleep hook (`DevicePoll::arm`, run
//! when its idle core is about to sleep, ADR 0009) on an AP panics with the device poll's message: the hooks run with
//! the device taken out of the reactor, like `poll`, and a loop nested there would never poll it.
//!
//! `harness = false`: own entry point and panic handler, like `ap_panic.rs`. The panic handler is the pass condition:
//! the device's poll reached the call, the panic is on CPU 1 and carries this check's message (not the "nested
//! `block_on`" one, which the BSP would hit first: its device polls run inside its own `block_on`).

#![no_std]
#![no_main]

extern crate alloc;

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id,
    reactor::{DevicePoll, DeviceSleep, DeviceSlot, block_on, set_device_poll},
    run_on, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
    time,
};

const MESSAGE: &str = "reactor::block_on from inside a device poll on CPU 1";

/// Set right before the forbidden call.
static REACHED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

struct Forbidden;

impl DevicePoll for Forbidden {
    fn poll(&mut self) -> bool {
        false
    }

    fn arm(&mut self) -> DeviceSleep {
        REACHED.store(true, Ordering::SeqCst);
        block_on(async {});
        DeviceSleep::Poll
    }
}

/// On CPU 1: installs the device; its idle loop arms it `IDLE_SPIN` after this call returns.
fn install(_: usize) -> u64 {
    set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(Forbidden)).is_ok() as u64
}

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("block_on_in_device_arm::forbidden_block_on_panics_on_an_ap... ");
    let installed = run_on(1, install, 0);
    if installed != Ok(1) {
        s_println!("[failed]");
        s_println!("Error: CPU 1 refused the device: {installed:?}");
        exit_qemu(QemuExitCode::Failed)
    }
    // CPU 1's panic handler exits QEMU; generous for TCG.
    let deadline = time::now() + time::Duration::from_secs(10);
    while time::now() < deadline {
        core::hint::spin_loop();
    }
    s_println!("[failed]");
    s_println!("Error: no panic on CPU 1 (its device's arm was reached: {})", REACHED.load(Ordering::SeqCst));
    exit_qemu(QemuExitCode::Failed)
}

/// Checks whether the formatted panic message contains `MESSAGE`, without allocating.
struct Contains {
    window: [u8; MESSAGE.len()],
    filled: usize,
    found: bool,
}

impl Write for Contains {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &byte in s.as_bytes() {
            if self.filled < self.window.len() {
                self.window[self.filled] = byte;
                self.filled += 1;
            } else {
                self.window.rotate_left(1);
                *self.window.last_mut().expect("MESSAGE is not empty") = byte;
            }
            self.found |= self.filled == self.window.len() && self.window == *MESSAGE.as_bytes();
        }
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut contains = Contains { window: [0; MESSAGE.len()], filled: 0, found: false };
    let _ = write!(contains, "{}", info.message());
    if REACHED.load(Ordering::SeqCst) && get_cpu_id() == 1 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
