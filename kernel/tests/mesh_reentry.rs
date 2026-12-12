//! Expected-panic test (roadmap 2.2): a nested `mesh::poll` (a `poll` from inside a `poll` callback) must panic in
//! debug builds instead of aliasing this core's consumers. Also checks, before `init`, that the mesh API refuses to
//! work instead of touching the (not yet set) per-CPU handle set.
//!
//! `harness = false`: own entry point and panic handler, like `ap_panic.rs`. The panic handler is the pass condition:
//! success only if the outer `poll` had delivered its message, the panic is on the BSP and carries the re-entry
//! message. Release builds do not panic: there the nested `poll` must return 0 and leave the outer one working.

#![no_std]
#![no_main]

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id,
    mesh::{self, BatchError, Message, SendError},
    run_on, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

const MESSAGE: &str = "mesh::poll re-entered on CPU 0";

/// Set inside the outer `poll` callback, right before the nested `poll`.
static NESTED_STARTED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    // Before `init`: no mesh, so everything is refused (and nothing reads GS, which is not set up yet).
    let early = Message::new(1, 1);
    let send_before = mesh::send(1, early);
    let batch_before = mesh::send_batch(1, &[early]);
    let poll_before = mesh::poll(usize::MAX, |_, _| {});

    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    // This test polls the mesh itself (on CPU 1 too): keep the reactors' run loops away from it. Never dropped.
    let _raw = sifrdb_kernel::reactor::detach_mesh();

    s_print!("mesh_reentry::nested_poll_panics... ");
    if send_before != Err(SendError::NotReady(early)) || batch_before != Err(BatchError::NotReady) || poll_before != 0 {
        s_println!("[failed]");
        s_println!("Error: before init: send {send_before:?}, send_batch {batch_before:?}, poll {poll_before}");
        exit_qemu(QemuExitCode::Failed)
    }

    // Normal use leaves the flags clear: a `send` from a `poll` callback is allowed, twice in a row.
    for round in 0..2u64 {
        let sent = run_on(1, |round| mesh::send(0, Message::new(7, round as u64)).is_ok() as u64, round as usize);
        if sent != Ok(1) {
            s_println!("[failed]");
            s_println!("Error: CPU 1 could not send to the BSP: {sent:?}");
            exit_qemu(QemuExitCode::Failed)
        }
        let mut reply = Ok(());
        let taken = mesh::poll(usize::MAX, |src, msg| reply = mesh::send(src, msg));
        let drained = run_on(1, |_| mesh::poll(usize::MAX, |_, _| {}) as u64, 0);
        if taken != 1 || reply.is_err() || drained != Ok(1) {
            s_println!("[failed]");
            s_println!("Error: round {round}: took {taken}, reply {reply:?}, CPU 1 drained {drained:?}");
            exit_qemu(QemuExitCode::Failed)
        }
    }

    let sent = run_on(1, |_| mesh::send(0, Message::new(9, 9)).is_ok() as u64, 0);
    if sent != Ok(1) {
        s_println!("[failed]");
        s_println!("Error: CPU 1 could not send to the BSP: {sent:?}");
        exit_qemu(QemuExitCode::Failed)
    }

    if !cfg!(debug_assertions) {
        // Release builds refuse a nested poll: it returns 0 and leaves the outer one intact.
        let mut nested = usize::MAX;
        let taken = mesh::poll(1, |_, _| nested = mesh::poll(1, |_, _| {}));
        let again = mesh::poll(usize::MAX, |_, _| {});
        if taken != 1 || nested != 0 || again != 0 {
            s_println!("[failed]");
            s_println!("Error: release nested poll: outer {taken}, nested {nested}, then {again}");
            exit_qemu(QemuExitCode::Failed)
        }
        s_println!("[ok] (release build: the nested poll was refused)");
        exit_qemu(QemuExitCode::Success)
    }

    let taken = mesh::poll(1, |src, msg| {
        if src == 1 && msg == Message::new(9, 9) {
            NESTED_STARTED.store(true, Ordering::SeqCst);
        }
        mesh::poll(1, |_, _| {});
    });

    s_println!("[failed]");
    s_println!("Error: a nested poll did not panic (outer poll took {taken})");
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
    if NESTED_STARTED.load(Ordering::SeqCst) && get_cpu_id() == 0 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
