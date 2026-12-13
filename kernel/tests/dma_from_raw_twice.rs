//! Expected-panic test (roadmap 3.2): rebuilding a lent DMA buffer twice (`DmaBuf::from_raw` with the same id while the
//! first handle is alive) must panic in debug builds instead of creating two owners of one buffer. Also checks, before
//! `init`, that the pools refuse to work (`NotReady`, no stats) instead of touching the per-CPU pointer.
//!
//! `harness = false`: own entry point and panic handler, like `mesh_reentry.rs`. The panic handler is the pass
//! condition: success only if the first `from_raw` succeeded, the panic is on the BSP and carries the message. Release
//! builds do not track buffer states, so they skip the second `from_raw` (it would be undefined behaviour there).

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
    dma::{self, DmaBuf, DmaError, SizeClass},
    get_cpu_id, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

/// Text only the debug state check prints (`track` in `memory/dma/pool.rs`): the "never carved" and "before init"
/// panics of `from_raw` also start with "dma: from_raw of buffer", so matching that prefix would accept them.
const MESSAGE: &str = "found it Some(Live), expected Lent";

/// Set right before the second `from_raw`.
static SECOND_STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    // Before `init`: no pools, so everything is refused (and nothing reads GS, which is not set up yet).
    let early = dma::alloc(SizeClass::Packet).err();
    let early_stats = dma::stats(SizeClass::Block);

    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));

    s_print!("dma_from_raw_twice::second_from_raw_panics... ");
    if early != Some(DmaError::NotReady) || early_stats.is_some() {
        s_println!("[failed]");
        s_println!("Error: before init: alloc {early:?}, stats {early_stats:?}");
        exit_qemu(QemuExitCode::Failed)
    }

    let buf = dma::alloc(SizeClass::Packet).unwrap_or_else(|e| panic!("alloc failed: {e:?}"));
    let (_, id) = buf.into_raw();
    // SAFETY: `id` came from `into_raw` just above; first rebuild.
    let first = unsafe { DmaBuf::from_raw(id) };

    if !cfg!(debug_assertions) {
        drop(first);
        s_println!("[ok] (release build: buffer states are not tracked)");
        exit_qemu(QemuExitCode::Success)
    }

    SECOND_STARTED.store(true, Ordering::SeqCst);
    // SAFETY: deliberately breaks the contract (a second rebuild): debug builds must panic before a handle exists.
    let second = unsafe { DmaBuf::from_raw(id) };
    core::mem::forget(second);
    core::mem::forget(first);

    s_println!("[failed]");
    s_println!("Error: a second from_raw of the same id did not panic");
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
    if SECOND_STARTED.load(Ordering::SeqCst) && get_cpu_id() == 0 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
