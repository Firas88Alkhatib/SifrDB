//! virtio-net's control queue on a real device (roadmap 4.3b): xtask boots this binary alone with `mq=on` on the user
//! network (`qemu_test::test_options`), where QEMU offers `CTRL_VQ | MQ` with `max_virtqueue_pairs` 1 (slirp has one
//! queue). The tap's multiqueue device (`cargo xtask e2e --net tap`) needs the host's tap; this runs in every
//! `qemu-test`.
//!
//! Checks: `init_multi` negotiates both features and sets up one pair and the control queue; `MQ_VQ_PAIRS_SET(1)` is
//! acknowledged (`MqStatus::Set`); the device refuses more pairs than its maximum and an unknown command class
//! (`ACK_ERR`, `MqStatus::Refused`), and the queue keeps working after a refusal; the driver refuses locally what it
//! cannot send; the data path still works (the gateway answers our ARP request); and the device comes up again after
//! being dropped (reset, control queue freed).
//!
//! `harness = false`: own entry point and panic handler (any panic fails).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::{format, string::String};
use core::panic::PanicInfo;

use bootloader_api::{BootInfo, entry_point};
use sifrdb_kernel::{
    BOOTLOADER_CONFIG,
    drivers::virtio_net::{self, MqStatus},
    net::{App, NetConfig, Stack},
    s_panic_println, s_print, s_println,
    testing::{QemuExitCode, exit_qemu},
};
use smoltcp::{iface::SocketSet, time::Instant};
use virtio_core::{
    net::{ctrl, net_feature},
    queue::UsedError,
};

const NAME: &str = "virtio_net_mq::the_control_queue_sets_pairs_and_reports_refusals";

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    sifrdb_kernel::init(boot_info).unwrap_or_else(|e| panic!("init failed: {e}"));
    s_print!("{NAME}... ");
    match check() {
        Ok(()) => {
            s_println!("[ok]");
            exit_qemu(QemuExitCode::Success)
        }
        Err(e) => {
            s_println!("[failed]");
            s_println!("Error: {e}");
            exit_qemu(QemuExitCode::Failed)
        }
    }
}

struct NoApp;

impl App for NoApp {
    fn poll(&mut self, _: &mut SocketSet<'_>, _: Instant) -> bool {
        false
    }
}

fn ensure(ok: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what()) }
}

fn check() -> Result<(), String> {
    let mut net = virtio_net::init_multi(4).map_err(|e| format!("init_multi: {e:?}"))?;
    let both = net_feature::CTRL_VQ | net_feature::MQ;
    ensure(net.features() & both == both, || {
        format!("features {:#x}: CTRL_VQ | MQ not negotiated (is the device `mq=on`?)", net.features())
    })?;
    ensure(net.max_pairs() == 1 && net.pairs() == 1, || format!("{} of max {} pairs", net.pairs(), net.max_pairs()))?;
    // One pair to use: init sends no command.
    ensure(net.mq_status() == MqStatus::NotUsed, || format!("status after init: {:?}", net.mq_status()))?;

    let set = net.set_pairs(1);
    ensure(set == Some(MqStatus::Set(1)), || format!("MQ_VQ_PAIRS_SET(1): {set:?}"))?;
    ensure(net.mq_status() == MqStatus::Set(1) && net.pairs() == 1, || format!("after set: {:?}", net.mq_status()))?;

    // More pairs than the device's maximum: the device refuses (sent raw: `set_pairs` refuses it locally).
    let cmd = ctrl::mq_vq_pairs_set(2).ok_or("no command for 2 pairs")?;
    let reply = net.control(&cmd);
    ensure(reply == Some(Ok(Some(ctrl::ACK_ERR))), || format!("MQ_VQ_PAIRS_SET(2) on a 1-pair device: {reply:?}"))?;
    ensure(MqStatus::of_reply(Ok(Some(ctrl::ACK_ERR)), 2) == MqStatus::Refused(ctrl::ACK_ERR), || "mapping".into())?;
    // An unknown class.
    let reply = net.control(&[0xEE, 0]);
    ensure(reply == Some(Ok(Some(ctrl::ACK_ERR))), || format!("unknown class: {reply:?}"))?;
    // The remaining mappings (no device produces them on purpose).
    ensure(MqStatus::of_reply(Ok(None), 3) == MqStatus::NoAnswer, || "mapping of no answer".into())?;
    let broken = MqStatus::of_reply(Err(UsedError::BadId { id: 9 }), 3);
    ensure(broken == MqStatus::Device(UsedError::BadId { id: 9 }), || {
        format!("mapping of a broken queue: {broken:?}")
    })?;

    // Refused locally, nothing sent.
    for (count, what) in [(0, "0 pairs"), (2, "more pairs than were set up")] {
        let local = net.set_pairs(count);
        ensure(local.is_none(), || format!("set_pairs({count}) ({what}): {local:?}"))?;
    }
    for (cmd, what) in [(&[][..], "an empty command"), (&[0u8; 33][..], "a 33-byte command")] {
        let local = net.control(cmd);
        ensure(local.is_none(), || format!("{what}: {local:?}"))?;
    }
    // The queue still works after the refusals.
    let again = net.set_pairs(1);
    ensure(again == Some(MqStatus::Set(1)), || format!("MQ_VQ_PAIRS_SET(1) again: {again:?}"))?;

    // The data path on the multiqueue-negotiated device: slirp's gateway answers our ARP request.
    let mut stack = Stack::new(net, NetConfig::SLIRP).map_err(|e| format!("stack: {e:?}"))?;
    let gateway = stack.announce_and_wait(&mut NoApp).map_err(|e| format!("announce: {e:?}"))?;
    ensure(gateway != [0; 6], || "the gateway's MAC is zero".into())?;
    // Dropped: the device is reset and its queues, the control queue included, freed; it comes up again.
    drop(stack);
    let net = virtio_net::init_multi(4).map_err(|e| format!("init_multi after the drop: {e:?}"))?;
    ensure(net.features() & both == both && net.pairs() == 1, || format!("again: features {:#x}", net.features()))?;
    Ok(())
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    s_panic_println!("[failed]");
    s_panic_println!("Error: unexpected panic: {}", info);
    exit_qemu(QemuExitCode::Failed)
}
