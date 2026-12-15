// Shared body of the `net_config_*` expected-panic tests (included by each; `MESSAGE` and `NAME` come from the
// includer). xtask passes these binaries (and only these) a broken fw_cfg file `opt/sifrdb/net`
// (`xtask/src/qemu_test.rs`, `extra_fw_cfg`); the kernel's normal boot path (`net::echo::serve_forever`) must stop
// with a panic naming the file and the fault, before it serves anything (it would serve for ever on slirp's addresses
// otherwise, and the run would time out). `harness = false`: own entry point and panic handler, like `ap_panic.rs`; the
// panic handler is the pass condition (the boot path had started, the panic is on the BSP and carries `MESSAGE`).

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id, net, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

/// Set right before the boot path, so a panic during `init` can't count as the expected one.
static STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("{NAME}... ");
    STARTED.store(true, Ordering::SeqCst);
    let e = net::echo::serve_forever();
    s_println!("[failed]");
    s_println!("Error: the boot path returned ({e:?}) instead of panicking");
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
    if STARTED.load(Ordering::SeqCst) && get_cpu_id() == 0 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
