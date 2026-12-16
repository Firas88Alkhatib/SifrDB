//! Controller state sequences (NVMe Base 2.0, 3.5.1 "Memory-based Controller Initialization", 3.6.2 "Normal
//! Shutdown", 3.7.2 "Controller Reset"), written against [`Registers`]: the kernel implements it with 32-bit volatile
//! accesses to BAR0, the host tests with a fake controller.
//!
//! The order is the spec's: [`disable`] (CC.EN = 0, wait for CSTS.RDY = 0), [`configure_admin`] (AQA, ASQ, ACQ while
//! disabled), [`enable`] (CC with EN = 1, wait for CSTS.RDY = 1 or CSTS.CFS), then admin commands; at the end
//! [`shutdown`] (CC.SHN = normal, wait for CSTS.SHST = complete) and [`disable`]. Every wait takes a `wait` closure
//! that spins once and returns `false` when the caller's deadline passed (CAP.TO for RDY transitions).
//!
//! Only 32-bit accesses: a 64-bit register (CAP, ASQ, ACQ) is two of them, low half first (Linux `lo_hi_readq`/
//! `lo_hi_writeq`; QEMU `nvme_write_bar` accepts `ASQ + 4`).

use crate::regs::{self, Cap, Cc, Csts, cc};

/// 32-bit access to the controller properties in BAR0 (`offset` from the BAR's start, 4-byte aligned).
pub trait Registers {
    fn read32(&self, offset: u32) -> u32;
    fn write32(&self, offset: u32, value: u32);

    /// A 64-bit register as two 32-bit reads, low half first.
    fn read64(&self, offset: u32) -> u64 {
        let low = self.read32(offset);
        u64::from(self.read32(offset + 4)) << 32 | u64::from(low)
    }

    /// A 64-bit register as two 32-bit writes, low half first.
    fn write64(&self, offset: u32, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }
}

/// Why a controller sequence failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// CSTS reads all ones: the device does not answer (not decoding its BAR, or gone).
    NotResponding,
    /// CSTS.RDY did not clear within the timeout after CC.EN = 0 (CSTS as last read).
    DisableTimeout(Csts),
    /// CSTS.RDY did not set within the timeout after CC.EN = 1, and CSTS.CFS stayed clear (CSTS as last read). A
    /// controller that refuses the configuration without reporting it ends here.
    EnableTimeout(Csts),
    /// CSTS.CFS set: the controller failed. QEMU reports an admin queue or CC setting it refuses this way at CC.EN = 1
    /// (`nvme_start_ctrl`). A reset (CC.EN = 0) clears it.
    Fatal(Csts),
    /// CSTS.SHST did not reach "complete" within the timeout after CC.SHN = normal.
    ShutdownTimeout(Csts),
    /// CAP.CSS lacks the NVM command set.
    NoNvmCommandSet,
    /// CAP.MQES = 0 (one-entry queues), which NVMe Base 2.0 3.1.3.1 calls invalid.
    MqesZero,
    /// The 4 KiB memory page size is outside CAP.MPSMIN..=MPSMAX.
    PageSize { mpsmin: u8, mpsmax: u8 },
    /// An admin queue size outside 2..=4096 entries.
    AdminQueueSize,
    /// An admin queue base address that is not 4 KiB aligned.
    Misaligned(u64),
}

impl InitError {
    pub const fn as_str(&self) -> &'static str {
        match self {
            InitError::NotResponding => "the controller does not answer (CSTS reads all ones)",
            InitError::DisableTimeout(_) => "CSTS.RDY did not clear after CC.EN = 0 within CAP.TO",
            InitError::EnableTimeout(_) => {
                "CSTS.RDY did not set after CC.EN = 1 within CAP.TO (configuration refused?)"
            }
            InitError::Fatal(_) => "controller fatal status (CSTS.CFS)",
            InitError::ShutdownTimeout(_) => "CSTS.SHST did not reach shutdown complete in time",
            InitError::NoNvmCommandSet => "CAP.CSS lacks the NVM command set",
            InitError::MqesZero => "CAP.MQES is 0 (invalid)",
            InitError::PageSize { .. } => "4 KiB pages are outside CAP.MPSMIN..=MPSMAX",
            InitError::AdminQueueSize => "admin queue size outside 2..=4096 entries",
            InitError::Misaligned(_) => "admin queue base not 4 KiB aligned",
        }
    }
}

/// CAP, read as two 32-bit halves.
pub fn read_cap(r: &impl Registers) -> Cap {
    Cap(r.read64(regs::CAP))
}

pub fn read_csts(r: &impl Registers) -> Csts {
    Csts(r.read32(regs::CSTS))
}

/// Checks what the driver needs from CAP: a valid MQES, the NVM command set and 4 KiB pages.
pub fn check_cap(cap: Cap) -> Result<(), InitError> {
    if cap.mqes() == 0 {
        return Err(InitError::MqesZero);
    }
    if !cap.supports_nvm() {
        return Err(InitError::NoNvmCommandSet);
    }
    if !(cap.mpsmin()..=cap.mpsmax()).contains(&Cc::DRIVER.mps) {
        return Err(InitError::PageSize { mpsmin: cap.mpsmin(), mpsmax: cap.mpsmax() });
    }
    Ok(())
}

/// Polls CSTS until `done` holds for it, CFS sets (`Fatal`, unless `fatal_ok`), it reads all ones, or `wait` gives up
/// (`timeout`). Returns the last CSTS.
fn poll_csts(
    r: &impl Registers,
    done: impl Fn(Csts) -> bool,
    fatal_ok: bool,
    timeout: fn(Csts) -> InitError,
    wait: &mut impl FnMut() -> bool,
) -> Result<Csts, InitError> {
    loop {
        let csts = read_csts(r);
        if csts.is_all_ones() {
            return Err(InitError::NotResponding);
        }
        if done(csts) {
            return Ok(csts);
        }
        if csts.fatal() && !fatal_ok {
            return Err(InitError::Fatal(csts));
        }
        if !wait() {
            return Err(timeout(csts));
        }
    }
}

/// Resets the controller (3.7.2): if CC.EN is set and CSTS.RDY still clear (an enable in progress), first waits for
/// RDY or CFS (3.5.1: the host waits for RDY to match EN before changing EN; a controller that failed its enable
/// sets CFS instead), then writes CC with EN and SHN clear and waits for RDY = 0. CFS does not stop the wait: a
/// reset is how CFS is cleared. Once this returns `Ok`, the controller has stopped processing its queues and
/// accesses no host memory, so the admin queues may be freed or reprogrammed.
pub fn disable(r: &impl Registers, mut wait: impl FnMut() -> bool) -> Result<(), InitError> {
    let value = r.read32(regs::CC);
    let csts = read_csts(r);
    if csts.is_all_ones() {
        return Err(InitError::NotResponding);
    }
    if value & cc::EN != 0 && !csts.ready() && !csts.fatal() {
        poll_csts(r, |c| c.ready() || c.fatal(), true, InitError::DisableTimeout, &mut wait)?;
    }
    if value & cc::EN != 0 || value & cc::SHN_MASK != 0 {
        r.write32(regs::CC, value & !(cc::EN | cc::SHN_MASK));
    }
    poll_csts(r, |c| !c.ready(), true, InitError::DisableTimeout, &mut wait)?;
    Ok(())
}

/// Admin queue placement and sizes (1-based entry counts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdminQueues {
    pub sq_phys: u64,
    pub sq_entries: u32,
    pub cq_phys: u64,
    pub cq_entries: u32,
}

/// Programs AQA, ASQ and ACQ (3.5.1 step 2). Call while the controller is disabled.
pub fn configure_admin(r: &impl Registers, queues: AdminQueues) -> Result<(), InitError> {
    let aqa = regs::aqa(queues.sq_entries, queues.cq_entries).ok_or(InitError::AdminQueueSize)?;
    for base in [queues.sq_phys, queues.cq_phys] {
        if !base.is_multiple_of(regs::PAGE_SIZE) {
            return Err(InitError::Misaligned(base));
        }
    }
    r.write32(regs::AQA, aqa);
    r.write64(regs::ASQ, queues.sq_phys);
    r.write64(regs::ACQ, queues.cq_phys);
    Ok(())
}

/// Enables the controller with `config` (3.5.1 steps 3–4): one CC write with every field and EN = 1, then waits for
/// CSTS.RDY = 1. `Fatal` if CSTS.CFS sets instead, `EnableTimeout` if neither happens before `wait` gives up. Call
/// after [`disable`] and [`configure_admin`].
pub fn enable(r: &impl Registers, config: Cc, mut wait: impl FnMut() -> bool) -> Result<(), InitError> {
    r.write32(regs::CC, Cc { enable: true, shn: 0, ..config }.encode());
    poll_csts(r, Csts::ready, false, InitError::EnableTimeout, &mut wait)?;
    Ok(())
}

/// Normal shutdown (3.6.2): CC.SHN = 01b (EN unchanged), then waits for CSTS.SHST = 10b. The controller then
/// processes no more commands; [`disable`] afterwards resets it so it can be enabled again.
pub fn shutdown(r: &impl Registers, mut wait: impl FnMut() -> bool) -> Result<(), InitError> {
    let value = r.read32(regs::CC) & !cc::SHN_MASK;
    r.write32(regs::CC, value | u32::from(cc::SHN_NORMAL) << cc::SHN_SHIFT);
    poll_csts(r, |c| c.shst() == Csts::SHST_COMPLETE, false, InitError::ShutdownTimeout, &mut wait)?;
    Ok(())
}
