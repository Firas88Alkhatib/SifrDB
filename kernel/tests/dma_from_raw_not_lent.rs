//! Expected-panic test (roadmap 3.2): `DmaBuf::from_raw` of an id that was never lent must not build a second owner.
//!
//! - Debug builds track buffer states: rebuilding the id of a buffer whose handle is still alive (never `into_raw`'d)
//!   panics in the state check (`found it Some(Live), expected Lent`).
//! - Release builds do not track states (`from_raw` of a live id is undefined behaviour there, by its `# Safety`
//!   contract), so this binary checks the check both builds keep instead: an id whose index was never carved panics
//!   (`never carved`) rather than handing out memory outside the pool.
//!
//! `harness = false`: own entry point and panic handler (see `dma_from_raw_twice.rs`).

#![no_std]
#![no_main]

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG,
    dma::{self, BufId, DmaBuf, SizeClass},
    get_cpu_id, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

const MESSAGE: &str =
    if cfg!(debug_assertions) { "found it Some(Live), expected Lent" } else { "that was never carved" };

/// Set right before the `from_raw` that must panic.
static STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("dma_from_raw_not_lent::from_raw_of_an_id_not_lent_panics... ");

    let live = dma::alloc(SizeClass::Block).unwrap_or_else(|e| panic!("alloc failed: {e:?}"));
    let id = if cfg!(debug_assertions) {
        live.id()
    } else {
        // The last index of a full pool: this core's block pool has carved one chunk, not eight.
        let max = (dma::BLOCK_CAP_CHUNKS * SizeClass::Block.per_chunk() - 1) as u32;
        BufId::new(get_cpu_id(), SizeClass::Block, max).expect("in range")
    };
    STARTED.store(true, Ordering::SeqCst);
    // SAFETY: deliberately breaks the contract (`id` was never lent): the pool must panic before a handle exists.
    let second = unsafe { DmaBuf::from_raw(id) };
    core::mem::forget(second);
    core::mem::forget(live);

    s_println!("[failed]");
    s_println!("Error: from_raw of an id that was not lent did not panic");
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
