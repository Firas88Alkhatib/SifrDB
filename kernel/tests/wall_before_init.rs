//! Own-entry-point test (roadmap 8.2b-i): the wall clock before and after the kernel's `init`. Before it (no TSC
//! frequency yet) `time::wall::init` is refused and changes nothing, there is no source, and the wall clock and the
//! cached time read 0, not a made-up time; after it there is a source, both read a plausible time, the boot CPU's
//! cached time is not ahead of the clock, and a second `time::wall::init` is refused. `harness = false`: the checks
//! must run before `init`, which the lib's test binary has already done.

#![no_std]
#![no_main]

use core::panic::PanicInfo;

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG, reactor, s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
    time::wall,
};

const NAME: &str = "wall_before_init::refused_before_time_init_and_twice";

/// 2020-01-01 and 2200-01-01 in Unix milliseconds: the window `init` accepts a source in.
const PLAUSIBLE_MS: core::ops::Range<u64> = 1_577_836_800_000..7_258_118_400_000;

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    // Before init: nothing may print yet; keep the results.
    let early_init = wall::init();
    let early_source = wall::source();
    let early_wall = wall::wall_ms();
    let early_cached = reactor::now_ms();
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
    check(early_init == Err("time::wall::init before time::init"), "wall::init before time::init was not refused");
    check(early_source.is_none(), "a wall-clock source before init");
    check(early_wall == 0, "the wall clock before init is not 0");
    check(early_cached == 0, "the cached time before init is not the wall clock (0)");
    // The refused early call did not keep the real one from running.
    check(wall::source().is_some(), "no wall-clock source after init");
    let before = wall::wall_ms();
    let cached = reactor::now_ms();
    check(PLAUSIBLE_MS.contains(&before), "the wall clock after init is outside 2020..2200");
    // The boot CPU's reactor took its first cached time from the clock when it was built: never 0, never ahead.
    check(PLAUSIBLE_MS.contains(&cached), "the cached time after init is outside 2020..2200");
    check(cached <= before, "the cached time after init is ahead of the clock");
    check(wall::init() == Err("time::wall::init called twice"), "a second wall::init was not refused");
    check(wall::wall_ms() >= before, "the wall clock went back over a refused init");
    check(reactor::now_ms() == cached, "the cached time moved outside a pass");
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
