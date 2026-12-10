//! Expected-panic test (roadmap 1.3): a panic on an AP, inside a cross-core call, must reach the panic handler on that
//! AP, which then exits QEMU. Proves an AP failure in a test reports instead of hanging the run.
//!
//! `harness = false`: own entry point and panic handler, like `page_fault.rs`. The panic handler is the pass
//! condition: success only if the call had started, the panic is on CPU 1 and carries the expected message.

#![no_std]
#![no_main]

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id, run_on, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

const MESSAGE: &str = "deliberate panic on an AP";

/// Set right before the call, so a panic during `init` can't count as the expected one.
static CALL_STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));

    s_print!("ap_panic::panic_on_an_ap_exits_qemu... ");
    CALL_STARTED.store(true, Ordering::SeqCst);
    let result = run_on(1, |_| panic!("{MESSAGE}"), 0);

    s_println!("[failed]");
    s_println!("Error: the call returned {result:?} instead of panicking on CPU 1");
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
    if CALL_STARTED.load(Ordering::SeqCst) && get_cpu_id() == 1 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
