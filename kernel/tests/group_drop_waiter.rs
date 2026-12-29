//! Expected-panic test (roadmap 7.5b): dropping a shared flush (`nvme::group::flush_shared`) while it waits for
//! another flush must panic, since the group may have named it the next leader and would then wait for it for good.
//!
//! On the boot CPU, one flush is polled once (it leads: its device flush is in flight) and a second one is polled once
//! (a flush is in flight, so it waits); then the second is dropped. `harness = false`: own entry point and panic
//! handler. The panic handler is the pass condition: the drop had started and the message names the waiting drop.

#![no_std]
#![no_main]

use core::{
    fmt::{self, Write},
    future::Future,
    panic::PanicInfo,
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Poll, Waker},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG,
    drivers::nvme::{self, storage},
    s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

const MESSAGE: &str = "dropped while waiting";

/// Set right before the waiting flush is dropped.
static DROPPING: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn fail(why: &str) -> ! {
    s_println!("[failed]");
    s_println!("Error: {why}");
    exit_qemu(QemuExitCode::Failed)
}

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("group_drop_waiter::dropping_a_waiting_flush_panics... ");
    if storage::installed().is_none() {
        let Ok(c) = nvme::init() else { fail("no NVMe controller") };
        if storage::start(c).is_err() {
            fail("storage did not start");
        }
    }
    if !storage::volatile_cache() {
        fail("the controller has no volatile write cache: flushes are skipped, nothing would wait");
    }
    let mut cx = Context::from_waker(Waker::noop());
    let mut leader = pin!(storage::flush_shared());
    if leader.as_mut().poll(&mut cx).is_ready() {
        fail("the first flush completed at its first poll");
    }
    {
        let mut waiter = pin!(storage::flush_shared());
        if let Poll::Ready(r) = waiter.as_mut().poll(&mut cx) {
            fail(match r {
                Ok(()) => "the second flush completed while the first was in flight",
                Err(_) => "the second flush failed at once",
            });
        }
        DROPPING.store(true, Ordering::SeqCst);
    }
    fail("dropping the waiting flush did not panic")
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
    if DROPPING.load(Ordering::SeqCst) && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic: {}", info);
    exit_qemu(QemuExitCode::Failed)
}
