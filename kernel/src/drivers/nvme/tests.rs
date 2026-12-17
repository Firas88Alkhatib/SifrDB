//! In-QEMU tests of the NVMe driver against QEMU's `-device nvme,serial=sifr0,drive=nvm0` behind a PCIe root port, on
//! xtask's 64 MiB raw image (`xtask/src/qemu.rs`, `NVME_IMAGE_SIZE`; `snapshot=on`, so nothing is written to it).
//! Every test brings the controller up with `init` and shuts it down (or drops it) before it ends, so tests share no
//! driver state; the boot probe (`probe_at_boot`) left the controller running with a queue pair per core, which the
//! test entry point records and stops (`snapshot_after_boot`) before any test.

use core::sync::atomic::{AtomicBool, Ordering};
use nvme_core::{
    InitError, Registers,
    cmd::{Command, cns},
    cqe::Status,
    ctrl::{self, AdminQueues},
    identify::{self, IdNamespace, IdentifyError},
    regs::{self, Cc, Csts},
};

use pci_crate::command;

use super::{ADMIN_ENTRIES, ADMIN_TIMEOUT, Bar0, Controller, NSID, NVME_CLASS, NvmeError, init};
use crate::{
    cpu::{cpu_count, get_cpu_id},
    dma::{self, DmaRegion, RegionAlign, SizeClass},
    run_on,
    time::{self, Duration},
};

// Compile-time: the controller can move to the core that drives it.
const fn assert_send<T: Send>() {}
const _: () = assert_send::<Controller>();

/// `xtask/src/qemu.rs` `NVME_IMAGE_SIZE`: the namespace is the whole image.
const IMAGE_BYTES: u64 = 64 << 20;
/// QEMU's PCI IDs and Identify strings (hw/nvme/ctrl.c `nvme_init_ctrl`, `nvme_init_pci`).
const QEMU_VID: u16 = 0x1B36;
const QEMU_SSVID: u16 = 0x1AF4;
const QEMU_MODEL: &str = "QEMU NVMe Ctrl";

fn up() -> Controller {
    init().unwrap_or_else(|e| panic!("nvme init failed: {e:?}"))
}

fn bar(c: &Controller) -> Bar0 {
    c.admin.regs
}

/// Block buffers of this core's pool not in use: carved minus free (after taking back remote frees).
fn blocks_in_use() -> usize {
    dma::reclaim(SizeClass::Block);
    let s = dma::stats(SizeClass::Block).expect("dma pools");
    s.carved - s.free_local
}

#[test_case]
fn nvme_identify_controller_matches_qemu() {
    let c = up();
    let id = c.identity();
    assert_eq!(id.vid, QEMU_VID);
    assert_eq!(id.vid, c.pci().vendor_id(), "Identify VID is the PCI vendor ID");
    assert_eq!(id.ssvid, QEMU_SSVID);
    assert_eq!(id.serial.as_str(), Some("sifr0"), "xtask's serial=sifr0");
    assert_eq!(id.model.as_str(), Some(QEMU_MODEL));
    assert!(!id.firmware.trimmed().is_empty(), "QEMU puts its version in FR");
    assert!(id.nn >= 1, "NN {}", id.nn);
    assert_eq!(id.ver, c.version().0, "Identify VER equals the VS register");
    assert_eq!(c.version().major(), 1);
    assert_eq!((id.sqes, id.cqes), (0x66, 0x44), "QEMU: 64-byte SQ and 16-byte CQ entries only");
    assert_eq!(id.mdts, 7, "QEMU's default mdts");
    assert_eq!(c.pci().class(), NVME_CLASS);
    let cap = c.cap();
    assert_eq!((cap.mqes(), cap.dstrd(), cap.mpsmin(), cap.to()), (0x7FF, 0, 0, 0xF), "QEMU's CAP");
    assert!(cap.supports_nvm());
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_namespace_is_the_whole_image_in_512_byte_blocks() {
    let c = up();
    let ns = c.namespace();
    assert_eq!(ns.nsid, NSID);
    assert_eq!(ns.id.lbads, 9, "QEMU's default logical block size is 512");
    assert_eq!(ns.id.block_size(), 512);
    assert_eq!(ns.id.nsze, IMAGE_BYTES / 512);
    assert_eq!(ns.id.ncap, ns.id.nsze);
    assert_eq!(ns.id.bytes(), IMAGE_BYTES);
    assert!(c.active_namespaces() >= 1);
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_active_namespace_list_holds_exactly_namespace_1() {
    let mut c = up();
    let mut ids = [0u32; 8];
    let n = c
        .admin
        .identify(cns::ACTIVE_NAMESPACES, 0, |b| {
            let mut n = 0;
            for id in identify::active_namespaces(b).expect("ordered list") {
                ids[n.min(7)] = id;
                n += 1;
            }
            n
        })
        .expect("identify active list");
    assert_eq!(&ids[..n], &[1], "xtask attaches one namespace");
    assert_eq!(c.active_namespaces(), 1);
    // The list starts after the given NSID: from 1, nothing is left.
    let after = c.admin.identify(cns::ACTIVE_NAMESPACES, 1, |b| identify::active_namespaces(b).map(Iterator::count));
    assert_eq!(after, Ok(Ok(0)));
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_inactive_and_invalid_namespaces_are_told_apart() {
    let mut c = up();
    // NSID 2 is valid (≤ NN) but not attached: QEMU returns a zeroed structure.
    assert_eq!(c.admin.identify(cns::NAMESPACE, 2, IdNamespace::parse), Ok(Err(IdentifyError::Inactive)));
    // The broadcast NSID is invalid for Identify Namespace: Invalid Namespace or Format, DNR.
    assert_eq!(
        c.admin.identify(cns::NAMESPACE, u32::MAX, IdNamespace::parse),
        Err(NvmeError::Command { opcode: 0x06, status: Status::INVALID_NAMESPACE_DNR })
    );
    // The controller is still usable.
    assert_eq!(c.admin.identify(cns::NAMESPACE, NSID, IdNamespace::parse), Ok(Ok(c.namespace().id)));
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_controller_is_ready_with_the_driver_configuration() {
    let c = up();
    let r = bar(&c);
    let csts = c.csts();
    assert!(csts.ready() && !csts.fatal(), "CSTS {csts:?}");
    assert_eq!(csts.shst(), Csts::SHST_NORMAL);
    assert_eq!(Cc::decode(r.read32(regs::CC)), Cc::DRIVER);
    assert_eq!(r.read32(regs::AQA), (ADMIN_ENTRIES - 1) << 16 | (ADMIN_ENTRIES - 1));
    let region = c.admin.region.as_ref().expect("admin region");
    assert_eq!(r.read64(regs::ASQ), region.phys().as_u64());
    assert_eq!(r.read64(regs::ACQ), region.phys().as_u64() + 4096);
    let cmd = c.pci().command();
    assert!(cmd & command::BUS_MASTER != 0 && cmd & command::MEMORY_SPACE != 0, "command {cmd:#x}");
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_shutdown_completes_then_resets() {
    let c = up();
    let r = bar(&c);
    let pci = c.pci();
    let report = c.shutdown().expect("shutdown");
    assert_eq!(report.csts.shst(), Csts::SHST_COMPLETE, "CSTS {:?}", report.csts);
    assert!(report.csts.ready(), "still enabled while the shutdown completes");
    crate::s_println!("nvme: shutdown in {} us", report.shutdown_us);
    // Then the reset: disabled, not ready, no DMA.
    assert_eq!(r.read32(regs::CC) & regs::cc::EN, 0);
    assert_eq!(ctrl::read_csts(&r), Csts(0));
    assert_eq!(pci.command() & command::BUS_MASTER, 0);
}

#[test_case]
fn nvme_init_drop_init_again() {
    let before = blocks_in_use();
    for round in 0..3 {
        let c = init().unwrap_or_else(|e| panic!("round {round}: {e:?}"));
        assert!(c.csts().ready());
        drop(c);
    }
    let c = up();
    assert_eq!(c.identity().serial.as_str(), Some("sifr0"));
    drop(c);
    assert_eq!(blocks_in_use(), before, "every Identify buffer went back to the pool");
}

#[test_case]
fn nvme_second_init_is_refused_while_claimed() {
    let c = up();
    assert!(matches!(init(), Err(NvmeError::AlreadyClaimed)));
    assert!(c.csts().ready(), "the refused init did not touch the controller");
    drop(c);
    drop(up());
}

#[test_case]
fn nvme_bad_opcode_returns_an_error_status() {
    let mut c = up();
    // C1h: vendor specific, unsupported by QEMU (`nvme_admin_cmd`: Invalid Command Opcode, DNR).
    let got = c.admin.execute(Command::new(0xC1, 0), ADMIN_TIMEOUT);
    assert_eq!(got, Err(NvmeError::Command { opcode: 0xC1, status: Status::INVALID_OPCODE_DNR }));
    assert!(!c.admin.broken, "an error status is a normal completion");
    // Many more commands than queue entries: the rings wrap (phase inverts) and stay consistent.
    for i in 0..3 * ADMIN_ENTRIES {
        let got = c.admin.identify(cns::CONTROLLER, 0, |b| b[4..9] == *b"sifr0");
        assert_eq!(got, Ok(true), "command {i}");
    }
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_command_timeout_is_reported_and_recovered() {
    let mut c = up();
    // Posted but never announced (no doorbell): the controller cannot complete it.
    c.admin.post(Command::new(0xC1, 0)).expect("post");
    let start = time::now();
    let got = c.admin.wait(Duration::from_millis(50));
    let waited = time::now() - start;
    assert!(matches!(got, Err(NvmeError::Timeout { opcode: 0xC1, csts }) if csts.ready()), "{got:?}");
    assert!(waited >= Duration::from_millis(50), "waited only {waited:?}");
    assert!(c.admin.broken);
    assert_eq!(c.admin.identify(cns::CONTROLLER, 0, |_| ()), Err(NvmeError::Broken));
    assert_eq!(c.admin.execute(Command::new(0xC1, 0), ADMIN_TIMEOUT), Err(NvmeError::Broken));
    // Dropping a broken controller still resets it; the next init works.
    drop(c);
    let c = up();
    assert!(c.csts().ready());
    c.shutdown().expect("shutdown");
}

#[test_case]
fn nvme_refused_enable_is_reported_and_init_recovers() {
    let c = up();
    let r = bar(&c);
    let cap = c.cap();
    let pci = c.pci();
    c.shutdown().expect("shutdown");
    // Bus mastering stays off: the controller never reaches the region.
    let region = DmaRegion::new(8192, RegionAlign::Page).expect("region");
    let queues = AdminQueues {
        sq_phys: region.phys().as_u64(),
        sq_entries: 2,
        cq_phys: region.phys().as_u64() + 4096,
        cq_entries: 2,
    };
    ctrl::configure_admin(&r, queues).expect("configure");
    // A memory page size above CAP.MPSMAX: QEMU's `nvme_start_ctrl` refuses it.
    let bad = Cc { mps: cap.mpsmax() + 1, ..Cc::DRIVER };
    let end = time::now() + Duration::from_millis(500);
    let got = ctrl::enable(&r, bad, || time::now() < end);
    assert!(
        matches!(got, Err(InitError::Fatal(csts)) if !csts.ready()) || matches!(got, Err(InitError::EnableTimeout(_))),
        "{got:?}"
    );
    crate::s_println!("nvme: refused enable reported as {got:?}");
    assert_eq!(pci.command() & command::BUS_MASTER, 0);
    // `init` resets the controller out of that state (EN = 1, CFS = 1) and comes up.
    let c = up();
    assert!(c.csts().ready() && !c.csts().fatal());
    c.shutdown().expect("shutdown");
    drop(region);
}

#[test_case]
fn nvme_comes_up_on_another_core() {
    if cpu_count() < 2 {
        return;
    }
    let me = get_cpu_id();
    let other = (me + 1) % cpu_count();
    fn on_core(_: usize) -> u64 {
        let c = init().unwrap_or_else(|e| panic!("nvme init on core {}: {e:?}", get_cpu_id()));
        let blocks = c.namespace().id.nsze;
        c.shutdown().expect("shutdown");
        blocks
    }
    assert_eq!(run_on(other, on_core, 0), Ok(IMAGE_BYTES / 512));
    // And back here afterwards.
    drop(up());
}

#[test_case]
fn nvme_identify_round_trip_cost() {
    let mut c = up();
    let n = 64u32;
    let start = time::now();
    for _ in 0..n {
        c.admin.identify(cns::CONTROLLER, 0, |_| ()).expect("identify");
    }
    let per = (time::now() - start).as_micros() / u128::from(n);
    crate::s_println!("nvme: Identify Controller round trip {per} us");
    c.shutdown().expect("shutdown");
}

/// Physical address of the controller's admin region (to check afterwards whether teardown freed or leaked it).
fn admin_phys(c: &Controller) -> x86_64::PhysAddr {
    c.admin.region.as_ref().expect("admin region").phys()
}

fn frame_is_free(phys: x86_64::PhysAddr) -> bool {
    crate::memory::frame_allocator::get_frame_allocator().is_free(phys)
}

/// CSTS.CFS raised while a command is pending. QEMU's `nvme_process_sq` sets CFS when it cannot read a submission
/// entry; with bus mastering off its DMA read fails. The driver must see CFS through its periodic CSTS check (well
/// before the command timeout), break the controller and keep the Identify buffer lent (the device may still write
/// it); teardown must still reset it, then free the admin region and give the buffer back (the reset was confirmed).
#[test_case]
fn nvme_cfs_during_a_command_is_fatal_and_leaks_the_buffer() {
    let mut c = up();
    let before = blocks_in_use();
    let phys = admin_phys(&c);
    c.pci().disable_bus_master();
    let start = time::now();
    let got = c.admin.identify(cns::CONTROLLER, 0, |_| ());
    let took = time::now() - start;
    assert!(matches!(got, Err(NvmeError::Fatal(csts)) if csts.fatal() && !csts.is_all_ones()), "{got:?}");
    assert!(took < ADMIN_TIMEOUT / 2, "CFS was only noticed at the timeout ({took:?})");
    assert!(c.admin.broken && c.admin.in_flight.is_some(), "the command is still the controller's");
    assert_eq!(blocks_in_use(), before + 1, "the Identify buffer the device may write was given back");
    assert_eq!(c.admin.identify(cns::CONTROLLER, 0, |_| ()), Err(NvmeError::Broken));
    assert_eq!(blocks_in_use(), before + 1, "a broken controller allocated another buffer");
    // Not ready (CFS): no shutdown, but the reset succeeds, so the admin region is freed.
    assert_eq!(c.shutdown().err(), Some(NvmeError::NotReady));
    assert!(frame_is_free(phys), "the admin region was leaked after a confirmed reset");
    assert_eq!(blocks_in_use(), before, "the confirmed reset did not give the Identify buffer back");
    let c = up();
    assert!(c.csts().ready() && !c.csts().fatal());
    c.shutdown().expect("shutdown");
}

/// Set by a test right before a teardown: `Admin::teardown` then treats its (real, successful) reset as
/// unconfirmed. QEMU always confirms a reset, so the leak path is unreachable otherwise. Consumed by the next teardown
/// (`swap`), so it never outlives the test that set it.
pub(super) static FAIL_NEXT_RESET: AtomicBool = AtomicBool::new(false);

/// A reset that cannot be confirmed: the controller may still write the admin queues, so teardown must leak the
/// admin region rather than free it, still clear bus mastering, report the failure and release the claim.
#[test_case]
fn nvme_unconfirmed_reset_leaks_the_admin_region() {
    let mut c = up();
    let pci = c.pci();
    let phys = admin_phys(&c);
    // Leave a command in flight too: a broken controller takes the same path.
    c.admin.broken = true;
    FAIL_NEXT_RESET.store(true, Ordering::Relaxed);
    let got = c.shutdown();
    assert!(!FAIL_NEXT_RESET.load(Ordering::Relaxed), "teardown did not consume the hook");
    assert!(matches!(got, Err(NvmeError::Init(InitError::DisableTimeout(_)))), "{got:?}");
    assert!(!frame_is_free(phys), "the admin region was freed although the reset was not confirmed");
    assert_eq!(pci.command() & command::BUS_MASTER, 0, "bus mastering left on after a failed reset");
    // The claim was released: a new controller comes up, on a fresh region.
    let c = up();
    assert!(c.csts().ready());
    assert_ne!(admin_phys(&c), phys, "the leaked region was handed out again");
    c.shutdown().expect("shutdown");
}

/// Memory decode lost under a live controller: QEMU then reads 0 from BAR0 (not all ones, as real hardware), so CSTS
/// looks reset although the controller (still enabled in QEMU) never saw CC.EN = 0. Teardown must still clear bus
/// mastering, so the device cannot reach the region it frees, and the next `init` (decode back on) really resets it.
#[test_case]
fn nvme_lost_memory_decode_still_stops_dma_and_init_recovers() {
    let c = up();
    let pci = c.pci();
    // SAFETY: clears memory decode only; the controller is ours (`c`) and is torn down right after.
    unsafe { pci.update_command(0, command::MEMORY_SPACE) };
    let csts = c.csts();
    assert!(csts == Csts(0) || csts.is_all_ones(), "decode off, yet CSTS reads {csts:?}");
    drop(c);
    assert_eq!(pci.command() & command::BUS_MASTER, 0, "bus mastering left on");
    let mut c = up();
    assert!(c.csts().ready() && !c.csts().fatal());
    assert_eq!(c.admin.identify(cns::NAMESPACE, NSID, IdNamespace::parse), Ok(Ok(c.namespace().id)));
    c.shutdown().expect("shutdown");
}

/// A completion whose command identifier is not the one in flight (the submission entry's CID is changed behind the
/// driver's back, so QEMU answers with another) is a protocol error: broken, consumed (the head moved), and the
/// controller resets and frees its region on teardown.
#[test_case]
fn nvme_completion_for_another_cid_is_a_protocol_error() {
    let mut c = up();
    let slot = usize::from(c.admin.sq.tail());
    let head = c.admin.cq.head();
    let cid = c.admin.post(Command::new(0xC1, 0)).expect("post");
    let entry = c.admin.region.as_ref().unwrap().ptr_at::<u32>(slot * 64).expect("slot");
    // SAFETY: inside the admin region (`ptr_at`), past the tail the controller has seen (no doorbell yet), so only
    // this core touches it.
    unsafe { entry.write_volatile(entry.read_volatile() & 0xFFFF | u32::from(cid ^ 0x5A5A) << 16) };
    c.admin.ring();
    let got = c.admin.wait(ADMIN_TIMEOUT);
    assert_eq!(got, Err(NvmeError::Protocol("completion for a command identifier not in flight")));
    assert!(c.admin.broken);
    assert_ne!(c.admin.cq.head(), head, "the completion was consumed");
    assert_eq!(c.admin.execute(Command::new(0xC1, 0), ADMIN_TIMEOUT), Err(NvmeError::Broken));
    let phys = admin_phys(&c);
    // Still ready: the shutdown and the reset both succeed.
    c.shutdown().expect("shutdown of a controller broken by a protocol error");
    assert!(frame_is_free(phys));
}

/// `check` refuses a completion for another submission queue and one whose SQ head is outside the submitted range,
/// and accepts the right one (fed directly: QEMU never posts such entries).
#[test_case]
fn nvme_completion_checks() {
    let mut c = up();
    let cid = c.admin.post(Command::new(0xC1, 0)).expect("post");
    let tail = c.admin.sq.tail();
    let good = nvme_core::cqe::Completion {
        result: 0,
        dw1: 0,
        sq_head: tail,
        sq_id: 0,
        cid,
        phase: c.admin.cq.phase(),
        status: Status::SUCCESS,
    };
    let cases = [
        (nvme_core::cqe::Completion { sq_id: 1, ..good }, "completion for another submission queue"),
        (
            nvme_core::cqe::Completion { cid: cid.wrapping_add(1), ..good },
            "completion for a command identifier not in flight",
        ),
        (
            nvme_core::cqe::Completion { sq_head: tail.wrapping_add(1) % ADMIN_ENTRIES as u16, ..good },
            "completion with an SQ head outside the submitted range",
        ),
        (
            nvme_core::cqe::Completion { sq_head: u16::MAX, ..good },
            "completion with an SQ head outside the submitted range",
        ),
    ];
    for (bad, why) in cases {
        c.admin.broken = false;
        assert_eq!(c.admin.check(bad, cid), Err(NvmeError::Protocol(why)), "{bad:?}");
        assert!(c.admin.broken, "{why}: not broken");
    }
    c.admin.broken = false;
    assert_eq!(c.admin.check(good, cid), Ok(good));
    assert!(!c.admin.broken);
    assert!(c.admin.sq.is_empty(), "the SQ head moved to the tail");
    // The command was never rung: leave it broken so teardown does not trust the queue.
    c.admin.broken = true;
    c.shutdown().expect("shutdown");
}

/// A stale completion at the head (the phase of the previous pass, even carrying the awaited command identifier) is
/// never consumed: after the completion queue wrapped, a command that cannot complete times out with the head
/// unmoved.
#[test_case]
fn nvme_stale_completion_is_never_consumed() {
    let mut c = up();
    // Init ran 3 commands; wrap the completion queue at least once more.
    for i in 0..ADMIN_ENTRIES + 1 {
        assert_eq!(c.admin.identify(cns::CONTROLLER, 0, |_| ()), Ok(()), "command {i}");
    }
    assert!(!c.admin.cq.phase(), "second pass: expected phase 0");
    let head = c.admin.cq.head();
    let cid = c.admin.next_cid;
    let stale = nvme_core::cqe::Completion {
        result: 0,
        dw1: 0,
        sq_head: c.admin.sq.tail().wrapping_add(1) % ADMIN_ENTRIES as u16,
        sq_id: 0,
        cid,
        phase: !c.admin.cq.phase(),
        status: Status::SUCCESS,
    };
    let at = super::ACQ_OFFSET + usize::from(head) * nvme_core::cqe::CQE_SIZE;
    let entry = c.admin.region.as_ref().unwrap().ptr_at::<[u32; 4]>(at).expect("cq slot");
    // SAFETY: inside the admin region; the controller writes this slot only after a command is rung, and none is.
    unsafe { entry.write_volatile(stale.to_dwords()) };
    assert_eq!(c.admin.post(Command::new(0xC1, 0)), Ok(cid));
    let got = c.admin.wait(Duration::from_millis(20));
    assert!(matches!(got, Err(NvmeError::Timeout { opcode: 0xC1, .. })), "{got:?}");
    assert_eq!(c.admin.cq.head(), head, "the stale entry was consumed");
    c.shutdown().expect("shutdown");
}

/// Init, Identify and shutdown many times on every core: same identity every round, no Identify buffer and no admin
/// region left behind on any core, and the claim always released.
#[test_case]
fn nvme_init_identify_shutdown_many_times_on_every_core() {
    const ROUNDS: usize = 8;
    fn rounds(n: usize) -> u64 {
        let before = blocks_in_use();
        for round in 0..n {
            let mut c = init().unwrap_or_else(|e| panic!("core {} round {round}: {e:?}", get_cpu_id()));
            assert_eq!(c.identity().vid, QEMU_VID);
            assert_eq!(c.namespace().id.nsze, IMAGE_BYTES / 512);
            let ns = c.admin.identify(cns::NAMESPACE, NSID, IdNamespace::parse);
            assert_eq!(ns, Ok(Ok(c.namespace().id)), "core {} round {round}", get_cpu_id());
            let phys = admin_phys(&c);
            let report = c.shutdown().expect("shutdown");
            assert_eq!(report.csts.shst(), Csts::SHST_COMPLETE);
            assert!(frame_is_free(phys), "core {} round {round}: admin region not freed", get_cpu_id());
        }
        assert_eq!(blocks_in_use(), before, "core {}: Identify buffers leaked", get_cpu_id());
        1 << get_cpu_id()
    }
    let me = get_cpu_id();
    let mut cores = rounds(ROUNDS);
    for cpu in (0..cpu_count()).filter(|&cpu| cpu != me) {
        cores |= run_on(cpu, rounds, ROUNDS).unwrap_or_else(|e| panic!("core {cpu}: {e:?}"));
    }
    assert_eq!(cores.count_ones() as usize, cpu_count(), "cores visited {cores:#b}");
    assert!(cpu_count() >= 2, "QEMU runs -smp 4: the test must cross cores");
}

/// What the boot probe (`probe_at_boot`, inside `init`) left, and what stopping it did; taken by the test entry point
/// before any test touches the controller.
struct AfterBoot {
    /// CSTS, CC and the command register as the boot left them.
    running: (u32, u32, u16),
    /// `storage::installed()` then.
    installed: Option<u64>,
    /// Bit per core: its reactor polled a storage device then.
    polling: u64,
    stopped: Result<super::ShutdownReport, NvmeError>,
    /// CSTS, CC and the command register after `storage::stop`.
    after_stop: (u32, u32, u16),
}

static AFTER_BOOT: spin::Once<AfterBoot> = spin::Once::new();

pub(crate) fn snapshot_after_boot() {
    AFTER_BOOT.call_once(|| {
        let device = crate::pci::devices().iter().find(|d| d.class() == NVME_CLASS).expect("an NVMe controller");
        let r = Bar0(device.map_bar(0).expect("BAR0"));
        let read = || (r.read32(regs::CSTS), r.read32(regs::CC), device.command());
        let running = read();
        let installed = super::storage::installed();
        let mut polling = 0;
        for cpu in 0..cpu_count() {
            let polls =
                run_on(cpu, |_| u64::from(crate::reactor::polls_device(crate::reactor::DeviceSlot::Storage)), 0);
            polling |= u64::from(polls == Ok(1)) << cpu;
        }
        let stopped = super::storage::stop();
        AfterBoot { running, installed, polling, stopped, after_stop: read() }
    });
}

/// The boot probe kept the controller running with an I/O queue pair on every core (each core's reactor polls it);
/// stopping it shut the controller down and reset it (CSTS 0, CC.EN 0), with bus mastering off and decode as found.
#[test_case]
fn nvme_boot_probe_kept_a_queue_per_core_and_stops_cleanly() {
    let boot = AFTER_BOOT.get().expect("the test entry point did not call snapshot_after_boot");
    let all = (1u64 << cpu_count()) - 1;
    let (csts, cc, cmd) = boot.running;
    assert!(Csts(csts).ready() && !Csts(csts).fatal(), "CSTS {csts:#x} after the boot probe");
    assert_eq!(Cc::decode(cc), Cc::DRIVER, "CC {cc:#x} after the boot probe");
    assert_ne!(cmd & command::BUS_MASTER, 0, "bus mastering off while queues are live");
    assert_eq!(boot.installed, Some(all), "cores with an I/O queue after boot");
    assert_eq!(boot.polling, all, "cores whose reactor polls their queue");
    let report = boot.stopped.as_ref().expect("storage::stop after boot");
    assert_eq!(report.csts.shst(), Csts::SHST_COMPLETE);
    let (csts, cc, cmd) = boot.after_stop;
    assert_eq!(csts, 0, "CSTS after stop");
    assert_eq!(cc & regs::cc::EN, 0, "CC {cc:#x} after stop");
    assert_eq!(cmd & command::BUS_MASTER, 0, "bus mastering left on by stop");
    let device = crate::pci::devices().iter().find(|d| d.class() == NVME_CLASS).expect("an NVMe controller");
    assert_eq!(cmd & command::MEMORY_SPACE, device.command_at_boot() & command::MEMORY_SPACE, "decode not as found");
    assert_eq!(super::storage::installed(), None);
    assert_eq!(super::storage::stop().err(), Some(NvmeError::TornDown), "a second stop");
}

/// An `Admin` dropped before the controller was enabled (bus mastering never on) frees its region at once, leaves
/// the controller reset with decode as found, and releases the claim.
#[test_case]
fn nvme_admin_dropped_before_enable_frees_and_releases() {
    let device = crate::pci::devices().iter().find(|d| d.class() == NVME_CLASS).expect("an NVMe controller");
    let admin = super::Admin::new(device, None).expect("admin");
    let phys = admin.region.as_ref().expect("region").phys();
    assert!(!admin.bus_master && !admin.enabled);
    assert!(matches!(init(), Err(NvmeError::AlreadyClaimed)));
    drop(admin);
    assert!(frame_is_free(phys), "the admin region was not freed");
    assert_eq!(device.command() & command::BUS_MASTER, 0);
    assert_eq!(device.command() & command::MEMORY_SPACE, device.command_at_boot() & command::MEMORY_SPACE);
    let c = up();
    assert!(c.csts().ready());
    c.shutdown().expect("shutdown");
}

/// A spent boot budget cuts a command's wait short (the default 2 s timeout is not waited out), and teardown still
/// gets its grace: the controller is reset and its region freed.
#[test_case]
fn nvme_budget_limits_every_wait() {
    let mut c = up();
    let phys = admin_phys(&c);
    c.admin.limit = Some(time::now() + Duration::from_millis(30));
    c.admin.post(Command::new(0xC1, 0)).expect("post");
    let start = time::now();
    let got = c.admin.wait(ADMIN_TIMEOUT);
    let took = time::now() - start;
    assert!(matches!(got, Err(NvmeError::Timeout { .. })), "{got:?}");
    assert!(took < ADMIN_TIMEOUT / 4, "the budget did not cut the wait ({took:?})");
    c.shutdown().expect("shutdown within the teardown grace");
    assert!(frame_is_free(phys));
}
