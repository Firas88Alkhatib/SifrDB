// Shared body of the `block_on_*` expected-panic tests (included by each; `CASE` and `NAME` come from the includer). A
// forbidden `reactor::block_on` must panic with its message on the BSP: from inside another `block_on` (`CASE_NESTED`),
// from inside a task's poll (`CASE_TASK`) or from inside a mesh poll callback (`CASE_IN_POLL`: the check that keeps
// message handlers, which the reactor runs inside its mesh poll, from calling `block_on`; a raw `mesh::poll` reaches it
// without a handler). `harness = false`: own entry point and panic handler, like `mesh_reentry.rs`; the panic handler
// is the pass condition (the forbidden call was reached, the panic is on the BSP and carries the expected message).

use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, get_cpu_id,
    mesh::{self, Message},
    reactor::{block_on, spawn},
    run_on, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

const CASE_NESTED: u8 = 0;
const CASE_TASK: u8 = 1;
const CASE_IN_POLL: u8 = 2;

const MESSAGE: &str = match CASE {
    CASE_NESTED => "nested reactor::block_on on CPU 0",
    CASE_TASK => "reactor::block_on from inside a task on CPU 0",
    CASE_IN_POLL => "reactor::block_on from inside a mesh poll callback (a message handler) on CPU 0",
    _ => panic!("unknown CASE"),
};

/// Set right before the forbidden call.
static REACHED: AtomicBool = AtomicBool::new(false);

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn forbidden() {
    REACHED.store(true, Ordering::SeqCst);
    block_on(async {});
}

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("{NAME}... ");
    match CASE {
        CASE_NESTED => block_on(async { forbidden() }),
        CASE_TASK => {
            if spawn(async { forbidden() }).is_err() {
                s_println!("[failed]");
                s_println!("Error: spawn failed");
                exit_qemu(QemuExitCode::Failed)
            }
            // Runs the task.
            block_on(async {
                let mut yielded = false;
                core::future::poll_fn(|cx| {
                    if yielded {
                        return core::task::Poll::Ready(());
                    }
                    yielded = true;
                    cx.waker().wake_by_ref();
                    core::task::Poll::Pending
                })
                .await
            });
        }
        CASE_IN_POLL => {
            // A message from CPU 1, taken by a raw `mesh::poll` on the BSP (outside `block_on` its loop does not run),
            // whose callback calls `block_on`.
            let sent = run_on(1, |_| mesh::send(0, Message::new(9, 9)).is_ok() as u64, 0);
            if sent != Ok(1) {
                s_println!("[failed]");
                s_println!("Error: CPU 1 could not send to the BSP: {sent:?}");
                exit_qemu(QemuExitCode::Failed)
            }
            mesh::poll(1, |_, _| forbidden());
        }
        _ => unreachable!(),
    }
    s_println!("[failed]");
    s_println!("Error: the forbidden block_on did not panic (reached: {})", REACHED.load(Ordering::SeqCst));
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
    if REACHED.load(Ordering::SeqCst) && get_cpu_id() == 0 && contains.found {
        s_panic_println!("[ok]");
        exit_qemu(QemuExitCode::Success)
    }
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic on CPU {}: {}", get_cpu_id(), info);
    exit_qemu(QemuExitCode::Failed)
}
