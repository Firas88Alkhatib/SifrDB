// Shared body of the `mmio_*` expected-panic tests (included by each; `CASE` and `NAME` come from the includer). An
// `Mmio` access outside the BAR (`CASE_OUT_OF_BOUNDS`: a 1-byte read at offset `len`, the tightest case) or not
// naturally aligned (`CASE_UNALIGNED`: a 4-byte read at offset 2) must panic in the bounds check before touching the
// device. `harness = false`: own entry point and panic handler, like `ap_panic.rs`; the panic handler is the pass
// condition (the access had started, the panic is on the BSP and carries the bounds-check message).

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering, compiler_fence},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id, pci, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

const CASE_OUT_OF_BOUNDS: u8 = 0;
const CASE_UNALIGNED: u8 = 1;

/// Start of `Mmio::ptr`'s assertion message ("MMIO access of {size} bytes at {offset} outside a {len}-byte BAR or
/// unaligned"): the access size distinguishes the cases.
const MESSAGE: &str = match CASE {
    CASE_OUT_OF_BOUNDS => "MMIO access of 1 bytes at",
    CASE_UNALIGNED => "MMIO access of 4 bytes at 0x2 ",
    _ => panic!("unknown CASE"),
};

/// Set right before the access, so a panic during `init` or the setup can't count as the expected one.
static ACCESS_STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("{NAME}... ");
    // QEMU's NVMe controller (xtask adds it to every VM), BAR0: 64-bit memory.
    let nvme = pci::find(0x1B36, 0x0010).next().expect("no NVMe controller");
    let bar = nvme.map_bar(0).expect("map_bar failed");
    let len = bar.len();
    assert!(len >= 0x1000 && len.is_power_of_two(), "BAR0 length {len:#x}");
    nvme.enable_memory();
    // In-bounds neighbours of the faulting access work (CAP and VS are read-only registers).
    let _ = bar.read_u32(0);
    let _ = bar.read_u32(8);

    ACCESS_STARTED.store(true, Ordering::SeqCst);
    compiler_fence(Ordering::SeqCst);
    let value = match CASE {
        CASE_OUT_OF_BOUNDS => u64::from(bar.read_u8(len)),
        _ => u64::from(bar.read_u32(2)),
    };

    s_println!("[failed]");
    s_println!("Error: the access returned {value:#x} instead of panicking");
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
    if ACCESS_STARTED.load(Ordering::SeqCst) && get_cpu_id() == 0 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
