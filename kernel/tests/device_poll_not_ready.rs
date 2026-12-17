//! Own-entry-point test (roadmap 4.2): before `reactor::init` (here: before the kernel's `init`), installing or
//! removing a device poll is `DevicePollError::NotReady` (not `NoDevice`/`Occupied`), the refused device is handed
//! back, and `polls_device` is false; after `init` the same calls work. `harness = false`: the checks must run before
//! `init`, which the lib's test binary has already done. The device is a zero-sized type, so its `Box` allocates
//! nothing before the heap exists.

#![no_std]
#![no_main]

use core::panic::PanicInfo;

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG,
    reactor::{DevicePoll, DevicePollError, DeviceSlot, polls_device, set_device_poll, take_device_poll},
    s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};

extern crate alloc;

const NAME: &str = "device_poll_not_ready::refused_before_init";

entry_point!(main, config = &BOOTLOADER_CONFIG);

struct Idle;

impl DevicePoll for Idle {
    fn poll(&mut self) -> bool {
        false
    }
}

fn main(boot_info: &'static mut BootInfo) -> ! {
    // Before init: nothing may print yet; keep the results.
    let set = set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(Idle)).map_err(|refused| refused.error);
    let take = take_device_poll(DeviceSlot::Net).map(|_| ()).err();
    let polls = polls_device(DeviceSlot::Net);
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("{NAME}... ");
    let mut failures = 0;
    let mut check = |ok: bool, what: &str| {
        if !ok {
            if failures == 0 {
                s_println!("[failed]");
            }
            failures += 1;
            s_println!("Error: {what}");
        }
    };
    check(set == Err(DevicePollError::NotReady), "set_device_poll before init was not NotReady");
    check(take == Some(DevicePollError::NotReady), "take_device_poll before init was not NotReady");
    check(!polls, "polls_device before init");
    // After init the same calls work (the BSP's reactor is up).
    check(set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(Idle)).is_ok(), "set_device_poll after init refused");
    check(polls_device(DeviceSlot::Net), "no device after set_device_poll");
    check(take_device_poll(DeviceSlot::Net).is_ok(), "take_device_poll after init refused");
    check(take_device_poll(DeviceSlot::Net).err() == Some(DevicePollError::NoDevice), "a second take was not NoDevice");
    if failures > 0 {
        exit_qemu(QemuExitCode::Failed)
    }
    s_println!("[ok]");
    exit_qemu(QemuExitCode::Success)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    s_panic_println!("[failed]");
    s_panic_println!("Error: {info}");
    exit_qemu(QemuExitCode::Failed)
}
