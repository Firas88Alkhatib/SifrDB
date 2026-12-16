//! The controller sequences against a fake controller that models QEMU's `hw/nvme/ctrl.c`: `nvme_write_bar`'s CC
//! handling (shutdown on a SHN 0 → non-zero edge, `nvme_start_ctrl` on an EN 0 → 1 edge, a reset that clears CC and
//! CSTS on EN 1 → 0) and `nvme_start_ctrl`'s checks (queue bases aligned to the page size, CC.CSS among CAP.CSS,
//! MPSMIN ≤ CC.MPS ≤ MPSMAX, ASQS and ACQS non-zero), with optional delays and stuck states.

use std::cell::{Cell, RefCell};

use nvme_core::{
    InitError, Registers,
    ctrl::{self, AdminQueues},
    regs::{self, Cap, Cc, Csts},
};
use proptest::prelude::*;

/// QEMU's CAP: MQES 0x7ff, CQR, TO 0xf, CSS NCSS | IOCSS, MPSMIN 0, MPSMAX 4.
const QEMU_CAP: u64 = 0x7ff | 1 << 16 | 0xf << 24 | (1 | 1 << 6) << 37 | 4 << 52;

#[derive(Default)]
struct Fake {
    cap: u64,
    cc: Cell<u32>,
    csts: Cell<u32>,
    aqa: Cell<u32>,
    asq: Cell<u64>,
    acq: Cell<u64>,
    /// CSTS reads before RDY follows an accepted enable (QEMU: 0).
    ready_after: Cell<u32>,
    /// CSTS reads before SHST reaches complete after a shutdown request.
    shutdown_after: Cell<u32>,
    /// Pending: (reads left, CSTS value then).
    pending: Cell<Option<(u32, u32)>>,
    /// A refused enable leaves CSTS 0 instead of setting CFS (what the brief feared QEMU does).
    silent_refusal: bool,
    /// The controller never clears RDY.
    stuck_ready: bool,
    /// The controller never sets RDY (but accepts the configuration).
    never_ready: bool,
    /// Every register reads all ones.
    gone: bool,
    writes: RefCell<Vec<(u32, u32)>>,
}

impl Fake {
    fn qemu() -> Fake {
        Fake { cap: QEMU_CAP, ..Fake::default() }
    }

    fn start(&self) -> bool {
        let cap = Cap(self.cap);
        let cc = Cc::decode(self.cc.get());
        let page = 1u64 << (12 + cc.mps);
        let aqa = self.aqa.get();
        self.asq.get().is_multiple_of(page)
            && self.acq.get().is_multiple_of(page)
            && cap.css() & (1 << cc.css) != 0
            && cc.mps >= cap.mpsmin()
            && cc.mps <= cap.mpsmax()
            && aqa & 0xfff != 0
            && aqa >> 16 & 0xfff != 0
    }

    fn set_after(&self, reads: u32, csts: u32) {
        if reads == 0 {
            self.csts.set(csts);
        } else {
            self.pending.set(Some((reads, csts)));
        }
    }
}

impl Registers for Fake {
    fn read32(&self, offset: u32) -> u32 {
        assert_eq!(offset % 4, 0, "unaligned read at {offset:#x}");
        if self.gone {
            return u32::MAX;
        }
        match offset {
            regs::CAP => self.cap as u32,
            0x04 => (self.cap >> 32) as u32,
            regs::VS => 0x0001_0400,
            regs::CC => self.cc.get(),
            regs::CSTS => {
                if let Some((left, value)) = self.pending.get() {
                    if left <= 1 {
                        self.csts.set(value);
                        self.pending.set(None);
                    } else {
                        self.pending.set(Some((left - 1, value)));
                    }
                }
                self.csts.get()
            }
            regs::AQA => self.aqa.get(),
            _ => panic!("read of {offset:#x}"),
        }
    }

    fn write32(&self, offset: u32, value: u32) {
        assert_eq!(offset % 4, 0, "unaligned write at {offset:#x}");
        self.writes.borrow_mut().push((offset, value));
        let half = |reg: &Cell<u64>, high: bool| {
            let v = reg.get();
            reg.set(if high { v & 0xffff_ffff | u64::from(value) << 32 } else { v & !0xffff_ffff | u64::from(value) });
        };
        match offset {
            regs::AQA => self.aqa.set(value),
            regs::ASQ => half(&self.asq, false),
            0x2C => half(&self.asq, true),
            regs::ACQ => half(&self.acq, false),
            0x34 => half(&self.acq, true),
            regs::CC => {
                let old = Cc::decode(self.cc.get());
                let new = Cc::decode(value);
                self.cc.set(value);
                let mut csts = self.csts.get();
                if new.shn != 0 && old.shn == 0 {
                    self.set_after(self.shutdown_after.get(), csts & !0xC | 0x8);
                    csts = if self.shutdown_after.get() == 0 { csts & !0xC | 0x8 } else { csts };
                } else if new.shn == 0 && old.shn != 0 {
                    csts &= !0xC;
                }
                if new.enable && !old.enable {
                    if !self.start() {
                        csts = if self.silent_refusal { 0 } else { 2 };
                    } else if self.never_ready {
                        csts = 0;
                    } else {
                        self.set_after(self.ready_after.get(), 1);
                        csts = if self.ready_after.get() == 0 { 1 } else { 0 };
                    }
                } else if !new.enable && old.enable {
                    // `nvme_ctrl_reset`: CSTS and CC cleared (unless the model is stuck).
                    self.pending.set(None);
                    self.cc.set(0);
                    self.csts.set(if self.stuck_ready { 1 } else { 0 });
                    return;
                }
                self.csts.set(csts);
            }
            _ => panic!("write of {offset:#x}"),
        }
    }
}

const QUEUES: AdminQueues = AdminQueues { sq_phys: 0x10_0000, sq_entries: 32, cq_phys: 0x10_1000, cq_entries: 32 };

/// A wait that allows `n` spins.
fn spins(n: u32) -> impl FnMut() -> bool {
    let mut left = n;
    move || {
        if left == 0 {
            return false;
        }
        left -= 1;
        true
    }
}

fn bring_up(f: &Fake) -> Result<(), InitError> {
    ctrl::check_cap(ctrl::read_cap(f))?;
    ctrl::disable(f, spins(10))?;
    ctrl::configure_admin(f, QUEUES)?;
    ctrl::enable(f, Cc::DRIVER, spins(10))
}

#[test]
fn qemu_comes_up_with_the_driver_configuration() {
    let f = Fake::qemu();
    bring_up(&f).unwrap();
    assert!(ctrl::read_csts(&f).ready());
    assert_eq!(f.aqa.get(), 0x001f_001f);
    assert_eq!((f.asq.get(), f.acq.get()), (QUEUES.sq_phys, QUEUES.cq_phys));
    assert_eq!(Cc::decode(f.cc.get()), Cc::DRIVER);
    // AQA, ASQ (low, high), ACQ (low, high), then CC last: the queues are in place before EN.
    let w = f.writes.borrow();
    let order: Vec<u32> = w.iter().map(|&(o, _)| o).collect();
    assert_eq!(order, [regs::AQA, regs::ASQ, 0x2C, regs::ACQ, 0x34, regs::CC]);
}

#[test]
fn cap_reads_low_half_first() {
    let f = Fake::qemu();
    assert_eq!(ctrl::read_cap(&f), Cap(QEMU_CAP));
}

#[test]
fn a_refused_configuration_is_fatal_and_a_reset_recovers() {
    // Misaligned ASQ is caught before the controller sees it.
    let f = Fake::qemu();
    ctrl::disable(&f, spins(1)).unwrap();
    assert_eq!(
        ctrl::configure_admin(&f, AdminQueues { sq_phys: 0x10_0200, ..QUEUES }),
        Err(InitError::Misaligned(0x10_0200))
    );
    // A page size beyond MPSMAX: QEMU sets CFS.
    ctrl::configure_admin(&f, QUEUES).unwrap();
    assert_eq!(ctrl::enable(&f, Cc { mps: 5, ..Cc::DRIVER }, spins(10)), Err(InitError::Fatal(Csts(2))));
    // EN = 1 with CFS: `disable` must not wait for RDY and must clear it.
    ctrl::disable(&f, spins(0)).unwrap();
    assert_eq!(ctrl::read_csts(&f), Csts(0));
    ctrl::enable(&f, Cc::DRIVER, spins(0)).unwrap();
    assert!(ctrl::read_csts(&f).ready());
}

#[test]
fn a_silent_refusal_times_out() {
    let f = Fake { silent_refusal: true, ..Fake::qemu() };
    ctrl::disable(&f, spins(1)).unwrap();
    ctrl::configure_admin(&f, QUEUES).unwrap();
    assert_eq!(ctrl::enable(&f, Cc { css: 1, ..Cc::DRIVER }, spins(5)), Err(InitError::EnableTimeout(Csts(0))));
    let f = Fake { never_ready: true, ..Fake::qemu() };
    assert_eq!(bring_up(&f), Err(InitError::EnableTimeout(Csts(0))));
}

#[test]
fn slow_ready_is_waited_for() {
    let f = Fake::qemu();
    f.ready_after.set(5);
    assert_eq!(bring_up(&f), Ok(()));
    let f = Fake::qemu();
    f.ready_after.set(20);
    assert_eq!(bring_up(&f), Err(InitError::EnableTimeout(Csts(0))), "10 spins are not enough");
}

#[test]
fn disable_waits_for_an_enable_in_progress() {
    // EN = 1 and RDY not yet set: wait for RDY first (3.5.1), then EN = 0.
    let f = Fake::qemu();
    f.ready_after.set(3);
    ctrl::configure_admin(&f, QUEUES).unwrap();
    assert_eq!(ctrl::enable(&f, Cc::DRIVER, spins(0)), Err(InitError::EnableTimeout(Csts(0))));
    let before = f.writes.borrow().len();
    ctrl::disable(&f, spins(10)).unwrap();
    assert!(f.pending.get().is_none(), "the pending RDY was reached before EN = 0");
    // EN (and SHN) cleared, the other fields kept (as Linux `nvme_disable_ctrl`).
    assert_eq!(f.writes.borrow()[before..], [(regs::CC, Cc { enable: false, ..Cc::DRIVER }.encode())]);
    assert_eq!(ctrl::read_csts(&f), Csts(0));
}

#[test]
fn disable_of_a_disabled_controller_writes_nothing() {
    let f = Fake::qemu();
    ctrl::disable(&f, spins(0)).unwrap();
    assert!(f.writes.borrow().is_empty());
}

#[test]
fn disable_times_out_on_a_stuck_controller() {
    let f = Fake { stuck_ready: true, ..Fake::qemu() };
    bring_up(&f).unwrap();
    assert_eq!(ctrl::disable(&f, spins(3)), Err(InitError::DisableTimeout(Csts(1))));
}

#[test]
fn shutdown_then_disable_then_up_again() {
    let f = Fake::qemu();
    bring_up(&f).unwrap();
    f.shutdown_after.set(4);
    ctrl::shutdown(&f, spins(10)).unwrap();
    assert_eq!(ctrl::read_csts(&f).shst(), Csts::SHST_COMPLETE);
    assert_eq!(Cc::decode(f.cc.get()), Cc { shn: 1, ..Cc::DRIVER }, "EN stays set during the shutdown");
    ctrl::disable(&f, spins(1)).unwrap();
    assert_eq!((f.cc.get(), ctrl::read_csts(&f)), (0, Csts(0)));
    bring_up(&f).unwrap();
}

#[test]
fn shutdown_times_out() {
    let f = Fake::qemu();
    bring_up(&f).unwrap();
    f.shutdown_after.set(100);
    assert_eq!(ctrl::shutdown(&f, spins(5)), Err(InitError::ShutdownTimeout(Csts(1))));
}

#[test]
fn a_missing_controller_is_reported() {
    let f = Fake { gone: true, ..Fake::qemu() };
    assert_eq!(ctrl::disable(&f, spins(1)), Err(InitError::NotResponding));
    assert_eq!(ctrl::enable(&f, Cc::DRIVER, spins(1)), Err(InitError::NotResponding));
    assert_eq!(ctrl::shutdown(&f, spins(1)), Err(InitError::NotResponding));
}

#[test]
fn cap_requirements() {
    assert_eq!(ctrl::check_cap(Cap(QEMU_CAP)), Ok(()));
    // Admin only: CSS = bit 7.
    assert_eq!(ctrl::check_cap(Cap(QEMU_CAP & !(0xff << 37) | 0x80 << 37)), Err(InitError::NoNvmCommandSet));
    assert_eq!(
        ctrl::check_cap(Cap(QEMU_CAP | 1 << 48)),
        Err(InitError::PageSize { mpsmin: 1, mpsmax: 4 }),
        "8 KiB minimum pages"
    );
    assert_eq!(
        ctrl::configure_admin(&Fake::qemu(), AdminQueues { sq_entries: 1, ..QUEUES }),
        Err(InitError::AdminQueueSize)
    );
}

proptest! {
    /// Any configuration QEMU would accept brings the fake up, any it refuses ends in `Fatal`, and a disable always
    /// recovers (so the next attempt starts clean).
    #[test]
    fn enable_matches_qemus_checks(
        sq_page in 0u64..1 << 20, cq_page in 0u64..1 << 20, misalign in prop::sample::select(vec![0u64, 0x1000, 0x800]),
        css in 0u8..8, mps in 0u8..16, sq in 2u32..=4096, cq in 2u32..=4096,
    ) {
        let f = Fake::qemu();
        let queues = AdminQueues {
            sq_phys: sq_page << 12, sq_entries: sq, cq_phys: (cq_page << 12) + misalign, cq_entries: cq,
        };
        ctrl::disable(&f, spins(1)).unwrap();
        if !misalign.is_multiple_of(4096) {
            prop_assert_eq!(ctrl::configure_admin(&f, queues), Err(InitError::Misaligned(queues.cq_phys)));
            return Ok(());
        }
        ctrl::configure_admin(&f, queues).unwrap();
        let config = Cc { css, mps, ..Cc::DRIVER };
        let accepted = Cap(QEMU_CAP).css() & (1 << css) != 0
            && mps <= 4
            && queues.sq_phys.is_multiple_of(1 << (12 + mps))
            && queues.cq_phys.is_multiple_of(1 << (12 + mps));
        let got = ctrl::enable(&f, config, spins(3));
        if accepted {
            prop_assert_eq!(got, Ok(()));
        } else {
            prop_assert_eq!(got, Err(InitError::Fatal(Csts(2))));
        }
        ctrl::disable(&f, spins(1)).unwrap();
        prop_assert_eq!(ctrl::read_csts(&f), Csts(0));
    }
}

/// CAP values the driver must refuse (NVMe Base 2.0 3.1.3.1), each a single change from QEMU's: no NVM command set
/// (admin only, nothing, or I/O command sets without NVM), a minimum page above 4 KiB, MQES 0 ("a value of 0h is
/// invalid"), and a CAP that reads all ones (device gone).
#[test]
fn cap_values_that_are_refused() {
    let css = |bits: u64| Cap(QEMU_CAP & !(0xff << 37) | bits << 37);
    assert_eq!(ctrl::check_cap(css(0)), Err(InitError::NoNvmCommandSet), "no command set at all");
    assert_eq!(ctrl::check_cap(css(1 << 6)), Err(InitError::NoNvmCommandSet), "IOCSS without NCSS");
    assert_eq!(ctrl::check_cap(css(1)), Ok(()), "NVM alone is enough");
    for mpsmin in 1..=15u64 {
        let cap = Cap(QEMU_CAP & !(0xf << 48) | mpsmin << 48 | 0xf << 52);
        assert!(matches!(ctrl::check_cap(cap), Err(InitError::PageSize { .. })), "MPSMIN {mpsmin}");
    }
    // MPSMIN = MPSMAX = 0: exactly 4 KiB pages, accepted.
    assert_eq!(ctrl::check_cap(Cap(QEMU_CAP & !(0xff << 48))), Ok(()));
    assert!(ctrl::check_cap(Cap(u64::MAX)).is_err(), "all ones");
    // MQES = 0 would mean one-entry I/O queues, which the spec calls invalid.
    assert!(ctrl::check_cap(Cap(QEMU_CAP & !0xffff)).is_err(), "MQES 0 accepted");
    assert_eq!(ctrl::check_cap(Cap(QEMU_CAP & !0xffff | 1)), Ok(()), "MQES 1 (two entries) is the minimum");
}

/// A shutdown that times out (or hits CFS) still leaves a controller `disable` can reset and bring up again: the
/// kernel's teardown resets after a failed shutdown.
#[test]
fn a_failed_shutdown_still_resets() {
    let f = Fake::qemu();
    bring_up(&f).unwrap();
    f.shutdown_after.set(1000);
    assert_eq!(ctrl::shutdown(&f, spins(3)), Err(InitError::ShutdownTimeout(Csts(1))));
    assert_eq!(Csts(f.csts.get()).shst(), Csts::SHST_NORMAL, "still processing the shutdown");
    ctrl::disable(&f, spins(1)).unwrap();
    assert_eq!((f.cc.get(), ctrl::read_csts(&f)), (0, Csts(0)));
    bring_up(&f).unwrap();

    // CFS while the shutdown is processed: reported as fatal, not waited out.
    f.shutdown_after.set(1000);
    f.csts.set(f.csts.get() | 2);
    assert_eq!(ctrl::shutdown(&f, spins(1000)), Err(InitError::Fatal(Csts(3))));
    ctrl::disable(&f, spins(1)).unwrap();
    bring_up(&f).unwrap();
}

/// Every wait gives up after exactly the spins it was allowed: no sequence spins past its deadline, or gives up
/// before it.
#[test]
fn waits_end_exactly_at_the_deadline() {
    for allowed in [0u32, 1, 7] {
        let f = Fake { never_ready: true, ..Fake::qemu() };
        ctrl::disable(&f, spins(0)).unwrap();
        ctrl::configure_admin(&f, QUEUES).unwrap();
        let mut calls = 0;
        let got = ctrl::enable(&f, Cc::DRIVER, || {
            calls += 1;
            calls <= allowed
        });
        assert_eq!(got, Err(InitError::EnableTimeout(Csts(0))));
        assert_eq!(calls, allowed + 1, "the wait was asked once more and said no");
    }
    // RDY after exactly `n` reads, with `n − 1` spins allowed: reached.
    let f = Fake::qemu();
    f.ready_after.set(4);
    ctrl::disable(&f, spins(0)).unwrap();
    ctrl::configure_admin(&f, QUEUES).unwrap();
    assert_eq!(ctrl::enable(&f, Cc::DRIVER, spins(3)), Ok(()));
}
