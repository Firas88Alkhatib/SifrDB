//! Bringing up the application processors: starting them (roadmap 1.2: INIT-SIPI-SIPI, one AP at a time, into the
//! real-mode trampoline in `trampoline.rs`, each on its own guarded stack), per-core init on every AP and a "core
//! ready" barrier (roadmap 1.3), cross-core calls (`call`) and the TSC warp check (`tsc_sync`).
//!
//! Startup sequence (Intel SDM Vol. 3A, "MP Initialization Example"; Linux `wakeup_secondary_cpu_via_init`): INIT
//! (level assert, no de-assert: modern CPUs ignore it), wait 10 ms, STARTUP with the trampoline page number, wait
//! 200 µs, a second STARTUP only if the AP has not signalled yet, then wait up to `AP_TIMEOUT` for the trampoline's
//! `ready` flag. KVM does not need the delays, TCG and real hardware do. In xAPIC mode `LapicState::write_icr` waits
//! for the delivery status to clear after each write, so the next write never overlaps a pending one.
//!
//! Each AP, in `ap_entry`: switches to the kernel's CR3, records its APIC ID, releases the trampoline's parameter
//! block (`ready`, so the BSP starts the next AP while this one keeps going), then runs the full per-core init
//! (`per_cpu_init`: IDT, LAPIC, GDT/TSS with guarded IST stacks, GS → its own `PerCPU`, interrupts on) and reports
//! `Ready` or `Failed(message)` in its [`ApStatus`]. The BSP waits for every AP to report (`wait_ready`), so `init`
//! returns only when every core is up, or an error naming the AP. Ready APs then idle in `call::serve` (`hlt` with
//! interrupts on) until asked to run something.

pub mod barrier;
pub mod call;
pub mod trampoline;
pub mod tsc_sync;

use alloc::{boxed::Box, format, vec::Vec};
use core::{
    arch::asm,
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use spin::Once;
use x86_64::{
    PhysAddr,
    registers::{
        control::{Cr0, Cr3, Cr4, Cr4Flags},
        model_specific::{Efer, Msr},
    },
};

use crate::{
    cpu::{
        CPU_MAP, CpuEntry, CpuID, current_apic_id, get_cpu_id,
        per_cpu::{per_cpu_init, with_local_apic},
        set_cpu_id,
    },
    memory::{
        boot_frame_allocator::BootFrameAllocator,
        vmm::{self, GuardedStack},
    },
    time::{self, Duration},
};
use trampoline::TrampolineParams;

/// Stack size of each AP (plus an unmapped guard page below it).
pub const AP_STACK_SIZE: u64 = 128 * 1024;
/// The trampoline page must be below this: conventional memory, under the legacy VGA hole, and a valid SIPI vector.
pub const TRAMPOLINE_LIMIT: u64 = 0xA_0000;
/// The transition page tables are loaded from 32-bit code.
const TRANSITION_TABLES_LIMIT: u64 = 1 << 32;
const PAGE: u64 = 4096;

/// ICR low dwords (SDM Vol. 3A, "Interrupt Command Register"): delivery mode INIT (101b) / STARTUP (110b) in bits
/// 8..11, level assert (bit 14), physical destination, no shorthand. STARTUP carries the page number in bits 0..8.
const ICR_INIT: u32 = 0x4500;
const ICR_STARTUP: u32 = 0x4600;

const INIT_DELAY: Duration = Duration::from_millis(10);
const SIPI_DELAY: Duration = Duration::from_micros(200);
/// How long an AP may take from the last STARTUP to `ready` before bring-up fails.
const AP_TIMEOUT: Duration = Duration::from_millis(100);
/// How long the APs may take, after the last one was started, to finish per-core init.
const AP_INIT_TIMEOUT: Duration = Duration::from_secs(1);

const IA32_PAT_MSR: u32 = 0x277;

/// Physical memory reserved for the trampoline before LLFree takes the rest.
struct LowMemory {
    trampoline: PhysAddr,
    /// Transition page tables: level 4, 3, 2, 1.
    tables: [PhysAddr; 4],
}

static LOW_MEMORY: Once<LowMemory> = Once::new();

/// Where an AP is in its bring-up (`ApStatus::state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ApState {
    /// Not started, or never reached Rust.
    Offline = 0,
    /// In `ap_entry`, running per-core init.
    Started = 1,
    /// Per-core init done; serving cross-core calls.
    Ready = 2,
    /// Per-core init failed; the message is in `ApStatus::error`. The AP halts with interrupts off.
    Failed = 3,
}

/// What each AP reports about itself. Written only by its own AP, read by others after an acquire load of `state`;
/// one cache line each, so APs never write the same line.
#[repr(C, align(64))]
pub struct ApStatus {
    /// An `ApState`; release stores by the AP publish the fields below.
    state: AtomicU32,
    /// The AP's APIC ID from CPUID (0 until it reports).
    apic_id: AtomicU32,
    /// RSP in `ap_entry`, to check the AP really runs on its own stack.
    rsp: AtomicU64,
    /// A `&'static str` (pointer and length) when `state` is `Failed`.
    error_ptr: AtomicUsize,
    error_len: AtomicUsize,
}

impl ApStatus {
    const fn new() -> ApStatus {
        ApStatus {
            state: AtomicU32::new(ApState::Offline as u32),
            apic_id: AtomicU32::new(0),
            rsp: AtomicU64::new(0),
            error_ptr: AtomicUsize::new(0),
            error_len: AtomicUsize::new(0),
        }
    }

    pub fn state(&self) -> ApState {
        match self.state.load(Ordering::Acquire) {
            1 => ApState::Started,
            2 => ApState::Ready,
            3 => ApState::Failed,
            _ => ApState::Offline,
        }
    }

    fn set(&self, state: ApState) {
        self.state.store(state as u32, Ordering::Release);
    }

    fn fail(&self, message: &'static str) {
        self.error_ptr.store(message.as_ptr() as usize, Ordering::Relaxed);
        self.error_len.store(message.len(), Ordering::Relaxed);
        self.set(ApState::Failed);
    }

    /// The AP's error message, once it reported `Failed`.
    pub fn error(&self) -> Option<&'static str> {
        if self.state() != ApState::Failed {
            return None;
        }
        let (ptr, len) = (self.error_ptr.load(Ordering::Relaxed), self.error_len.load(Ordering::Relaxed));
        // SAFETY: `fail` stored the pointer and length of a `&'static str` before the release store of `Failed`, which
        // the acquire load in `state()` saw; the string lives forever and is valid UTF-8.
        Some(unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr as *const u8, len)) })
    }
}

/// Indexed by CPU index (entry 0, the BSP, stays empty).
static AP_STATUS: Once<Box<[ApStatus]>> = Once::new();
/// The AP stacks, indexed by CPU index − 1.
static AP_STACKS: Once<Vec<GuardedStack>> = Once::new();

/// Takes the trampoline page (the lowest free page below `TRAMPOLINE_LIMIT`, never page 0) and the transition page
/// tables (the highest free pages below 4 GiB, sparing low memory) from the boot allocator. Call before `memory::init`, so LLFree never owns them; they stay reserved forever (the
/// trampoline page holds the GDT each AP runs on until `per_cpu_init` loads its own).
pub fn reserve_low_memory(bfa: &mut BootFrameAllocator) -> Result<(), &'static str> {
    if LOW_MEMORY.get().is_some() {
        return Err("AP trampoline memory is already reserved");
    }
    let trampoline =
        bfa.alloc_below(TRAMPOLINE_LIMIT, PAGE, PAGE).ok_or("no free page below 0xA0000 for the AP trampoline")?;
    let mut tables = [PhysAddr::zero(); 4];
    for table in &mut tables {
        *table = bfa
            .alloc_top_below(TRANSITION_TABLES_LIMIT, PAGE, PAGE)
            .ok_or("no free page below 4 GiB for the AP transition page tables")?;
    }
    LOW_MEMORY.call_once(|| LowMemory { trampoline, tables });
    Ok(())
}

/// Brings up every AP: starts them one at a time (`start_aps`), waits until each one finished its per-core init (the
/// "core ready" barrier), then checks that the TSCs agree across cores. Call once on the BSP, after `per_cpu_init` (it
/// sends IPIs through this core's LAPIC), `time::init` (delays) and `time::init_lapic_timer` (APs use the frequency
/// calibrated on the BSP and never recalibrate).
pub fn init() -> Result<(), &'static str> {
    let map = CPU_MAP.get().ok_or("CPU map not initialized")?;
    let started_at = time::now();
    start_aps()?;
    let statuses = AP_STATUS.get().ok_or("APs not started")?;
    wait_ready(statuses, map, AP_INIT_TIMEOUT)?;
    let elapsed = time::now() - started_at;
    info!(
        "smp: {} APs ready in {}.{:03} ms (started and per-core init done; trampoline at {:#x})",
        map.len() - 1,
        elapsed.as_millis(),
        elapsed.subsec_micros() % 1000,
        LOW_MEMORY.get().map_or(0, |low| low.trampoline.as_u64()),
    );
    tsc_sync::check()?;
    Ok(())
}

/// Starts every AP in the CPU map, one at a time, and waits until each one has left the trampoline (its per-core init
/// then runs while the next AP starts).
fn start_aps() -> Result<(), &'static str> {
    let low = LOW_MEMORY.get().ok_or("AP trampoline memory not reserved")?;
    let map = CPU_MAP.get().ok_or("CPU map not initialized")?;

    if Cr4::read().contains(Cr4Flags::L5_PAGING) {
        return Err("5-level paging is not supported by the AP trampoline");
    }
    let (l4, _) = Cr3::read();
    // SAFETY: only the boot CPU runs; the tables were reserved for this and nothing else uses them; `l4` is active.
    let transition_cr3 =
        unsafe { trampoline::build_transition_tables(low.tables, low.trampoline, l4.start_address()) }?;
    let bsp = trampoline::BspState {
        cr0: Cr0::read_raw(),
        cr4: Cr4::read_raw(),
        efer: Efer::read_raw(),
        // SAFETY: IA32_PAT exists on every x86_64 CPU; reading it has no side effect.
        pat: unsafe { Msr::new(IA32_PAT_MSR).read() },
        kernel_cr3: {
            let (frame, low_bits) = Cr3::read_raw();
            frame.start_address().as_u64() | u64::from(low_bits)
        },
        entry: ap_entry as *const () as u64,
    };
    // SAFETY: the trampoline page is reserved for this (below 1 MiB, never in LLFree) and no AP runs yet.
    let params = unsafe { trampoline::install(low.trampoline, transition_cr3, &bsp) }?;
    // 8 bits, so it can't spill into the ICR's delivery-mode bits.
    let vector = u32::from(u8::try_from(low.trampoline.as_u64() / PAGE).map_err(|_| "trampoline page above 1 MiB")?);

    AP_STATUS.call_once(|| map.iter().map(|_| ApStatus::new()).collect());
    // Before any AP runs: a ready AP serves its mailbox.
    call::init(map.len())?;
    let mut stacks = Vec::with_capacity(map.len().saturating_sub(1));
    for entry in &map[1..] {
        let stack = vmm::alloc_stack(AP_STACK_SIZE)?;
        // SAFETY: `params` is the installed block; the previous AP (if any) signalled `ready`, after which it no longer
        // reads the block, and this AP is not started yet.
        unsafe { trampoline::prepare(params, entry.cpu_id.as_usize(), stack.top()) };
        stacks.push(stack);
        start_one(entry.apic_id, vector, params)?;
    }
    AP_STACKS.call_once(|| stacks);
    Ok(())
}

/// The "core ready" barrier: waits until every AP in `map` (entries 1..) reports `Ready` in `statuses`, giving them
/// `timeout` in total. Fails on the first AP that reports `Failed` or is still not ready at the deadline, with a
/// message naming it (formatted once and leaked: boot fails anyway).
fn wait_ready(statuses: &[ApStatus], map: &[CpuEntry], timeout: Duration) -> Result<(), &'static str> {
    let ticks = time::nanos_to_tsc(timeout);
    let start = time::tsc::read();
    for entry in map.iter().skip(1) {
        let cpu = entry.cpu_id.as_usize();
        let status = statuses.get(cpu).ok_or("no status slot for an AP")?;
        loop {
            match status.state() {
                ApState::Ready => break,
                ApState::Failed => {
                    let message = status.error().unwrap_or("unknown error");
                    let message = format!("smp: CPU {cpu} (APIC ID {}) failed per-core init: {message}", entry.apic_id);
                    error!("{message}");
                    return Err(message.leak());
                }
                state @ (ApState::Offline | ApState::Started) => {
                    if time::tsc::read().wrapping_sub(start) > ticks {
                        let message = format!(
                            "smp: CPU {cpu} (APIC ID {}) not ready within {timeout:?} (state {state:?})",
                            entry.apic_id
                        );
                        error!("{message}");
                        return Err(message.leak());
                    }
                    core::hint::spin_loop();
                }
            }
        }
    }
    Ok(())
}

/// The flag at `field` in the parameter block, as an atomic.
///
/// # Safety
///
/// `field` points into the installed parameter block (4-byte aligned, valid forever).
unsafe fn flag<'a>(field: *mut u32) -> &'a AtomicU32 {
    // SAFETY: forwarded from the caller; the AP and the BSP only access it atomically (or before the AP starts).
    unsafe { AtomicU32::from_ptr(field) }
}

/// INIT-SIPI-SIPI to `apic_id`, then waits for its `ready` flag.
fn start_one(apic_id: u32, vector: u32, params: *mut TrampolineParams) -> Result<(), &'static str> {
    // SAFETY: `params` is the installed block (see `start_aps`); the AP sets these flags with atomic stores.
    let (started, ready) = unsafe { (flag(&raw mut (*params).started), flag(&raw mut (*params).ready)) };
    // `write_icr` fences before an x2APIC WRMSR, so the parameter writes are visible before the AP can run.
    let send = |low: u32| {
        // SAFETY: `per_cpu_init` ran on the BSP; the closure does not re-enter `with_local_apic`. INIT and STARTUP
        // target only `apic_id`, an AP from the MADT that is not running yet.
        unsafe { with_local_apic(|lapic| lapic.write_icr(apic_id, low)) }
    };
    // SAFETY: as above.
    let x2apic = unsafe { with_local_apic(|lapic| lapic.regs().is_x2apic()) };
    if !x2apic && apic_id > 0xFF {
        return Err("AP APIC ID does not fit an xAPIC destination");
    }

    send(ICR_INIT);
    time::busy_wait(INIT_DELAY);
    send(ICR_STARTUP | vector);
    time::busy_wait(SIPI_DELAY);
    if started.load(Ordering::Acquire) == 0 {
        send(ICR_STARTUP | vector);
    }

    let timeout = time::nanos_to_tsc(AP_TIMEOUT);
    let start = time::tsc::read();
    while ready.load(Ordering::Acquire) == 0 {
        if time::tsc::read().wrapping_sub(start) > timeout {
            error!(
                "smp: AP with APIC ID {apic_id} did not report within {AP_TIMEOUT:?} (trampoline {})",
                if started.load(Ordering::Acquire) == 0 { "never entered" } else { "entered" }
            );
            return Err("an AP did not start");
        }
        core::hint::spin_loop();
    }
    Ok(())
}

/// Rust entry of an AP, called by the trampoline's 64-bit stub with interrupts off, on the AP's own stack, still on the
/// transition page tables (which share the kernel's mappings). Switches to the kernel's CR3, reports its APIC ID and
/// releases the parameter block, runs per-core init, reports `Ready` (or `Failed`) and serves cross-core calls.
extern "sysv64" fn ap_entry(cpu_index: u64, params: *mut TrampolineParams) -> ! {
    // SAFETY: `params` is the parameter block's address in the physical-memory window, mapped in both page-table sets. The kernel's CR3
    // maps everything the transition tables map except the identity-mapped trampoline page, which this code no longer
    // uses (it runs in kernel text on a kernel stack, and GDTR holds the GDT's physical-memory-window address).
    unsafe {
        let cr3 = core::ptr::read_volatile(&raw const (*params).kernel_cr3);
        asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags));
    }
    let index = cpu_index as usize;
    let rsp: u64;
    // SAFETY: reads RSP into a register.
    unsafe { asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags)) };
    // Without a status slot this AP can't report; it never sets `ready`, so the BSP times out and fails the boot.
    let Some(status) = AP_STATUS.get().and_then(|s| s.get(index)) else { park() };
    status.apic_id.store(current_apic_id().unwrap_or(u32::MAX), Ordering::Relaxed);
    status.rsp.store(rsp, Ordering::Relaxed);
    status.set(ApState::Started);
    // The last read of the parameter block was `kernel_cr3` above: from here the BSP may reuse it for the next AP.
    // SAFETY: `ready` is in the installed parameter block (see `start_one`).
    unsafe { flag(&raw mut (*params).ready) }.store(1, Ordering::Release);

    match ap_init(index) {
        Ok(()) => {
            status.set(ApState::Ready);
            call::serve()
        }
        Err(message) => {
            status.fail(message);
            park()
        }
    }
}

/// Per-core init of AP `index` (interrupts off on entry, on when it succeeds).
fn ap_init(index: usize) -> Result<(), &'static str> {
    let map = CPU_MAP.get().ok_or("CPU map not initialized")?;
    let entry = map.get(index).ok_or("CPU index not in the CPU map")?;
    if current_apic_id() != Some(entry.apic_id) {
        return Err("APIC ID does not match the CPU map entry this AP was started for");
    }
    // GS → this core's `CpuEntry` first: the heap (per-CPU slab) and LLFree (per-core reservation) use `get_cpu_id`.
    set_cpu_id(CpuID::new(index))?;
    per_cpu_init()?;
    if get_cpu_id() != index {
        return Err("per_cpu_init picked another CPU index");
    }
    // Before `Ready`: once `smp::init` sees every AP ready it calls them (the TSC warp check), so they must already
    // accept calls.
    call::set_online()
}

/// Halts forever with interrupts off (only NMI, INIT or SIPI wake the core). An NMI panics through the IDT only if this
/// core got as far as `gdt.load()` in `per_cpu_init` (the NMI gate uses an IST stack, which needs the TSS); before that
/// it triple-faults.
fn park() -> ! {
    loop {
        // SAFETY: `cli; hlt` only stops this core; it touches no memory.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

#[cfg(test)]
/// The APIC ID AP `cpu_index` reported, if it did (`None` for the BSP, index 0).
pub fn reported_apic_id(cpu_index: usize) -> Option<u32> {
    let status = AP_STATUS.get()?.get(cpu_index)?;
    // `apic_id` is published by the release store of `Started` (acquired in `state`).
    (status.state() != ApState::Offline).then(|| status.apic_id.load(Ordering::Relaxed))
}

#[cfg(test)]
/// The stack of AP `cpu_index` (≥ 1).
pub fn ap_stack(cpu_index: usize) -> Option<GuardedStack> {
    AP_STACKS.get()?.get(cpu_index.checked_sub(1)?).copied()
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::sync::atomic::Ordering;

    use x86_64::PhysAddr;

    use super::{
        AP_STACK_SIZE, AP_STATUS, ApState, ApStatus, LOW_MEMORY, TRAMPOLINE_LIMIT, ap_stack, reported_apic_id,
        wait_ready,
    };
    use crate::{
        cpu::CPU_MAP,
        memory::{frame_allocator::get_frame_allocator, vmm},
        time::Duration,
    };

    #[test_case]
    fn every_ap_finished_per_core_init() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        let status = AP_STATUS.get().expect("APs not started");
        assert!(map.len() >= 2, "no APs in the CPU map");
        assert_eq!(status[0].state(), ApState::Offline, "the BSP has no AP status");
        for entry in &map[1..] {
            let cpu = entry.cpu_id.as_usize();
            assert_eq!(status[cpu].state(), ApState::Ready, "CPU {cpu}");
            assert_eq!(status[cpu].error(), None);
        }
    }

    /// A fake set of statuses where every AP is ready except `bad`, which is in `state` (with `error` if it failed).
    fn statuses(bad: usize, state: ApState, error: &'static str) -> Vec<ApStatus> {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        let all: Vec<ApStatus> = map.iter().map(|_| ApStatus::new()).collect();
        for (cpu, status) in all.iter().enumerate().skip(1) {
            if cpu != bad {
                status.set(ApState::Ready);
            } else if state == ApState::Failed {
                status.fail(error);
            } else {
                status.set(state);
            }
        }
        all
    }

    #[test_case]
    fn barrier_passes_when_every_ap_is_ready() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        assert_eq!(wait_ready(&statuses(usize::MAX, ApState::Ready, ""), map, Duration::from_millis(1)), Ok(()));
    }

    #[test_case]
    fn barrier_reports_a_failed_ap_with_its_message() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        let last = map.len() - 1;
        let err = wait_ready(&statuses(last, ApState::Failed, "no LAPIC"), map, Duration::from_secs(1))
            .expect_err("a failed AP passed the barrier");
        assert!(err.contains(&alloc::format!("CPU {last} ")), "{err}");
        assert!(err.contains("no LAPIC"), "{err}");
    }

    #[test_case]
    fn barrier_times_out_on_an_ap_that_never_finishes() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        for state in [ApState::Started, ApState::Offline] {
            let err = wait_ready(&statuses(1, state, ""), map, Duration::from_millis(5))
                .expect_err("a stuck AP passed the barrier");
            assert!(err.contains("CPU 1 ") && err.contains("not ready"), "{err}");
        }
    }

    #[test_case]
    fn every_ap_reported_its_apic_id() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        // xtask runs QEMU with -smp 4: at least one AP, so this test is not vacuous.
        assert!(map.len() >= 2, "no APs in the CPU map");
        let mut started = 0;
        for entry in &map[1..] {
            let index = entry.cpu_id.as_usize();
            assert_eq!(reported_apic_id(index), Some(entry.apic_id), "CPU {index} reported the wrong APIC ID");
            started += 1;
        }
        assert_eq!(started, map.len() - 1);
        assert_eq!(reported_apic_id(0), None, "the BSP is not an AP");
    }

    #[test_case]
    fn each_ap_ran_on_its_own_guarded_stack() {
        let map = CPU_MAP.get().expect("CPU map not initialized");
        let status = AP_STATUS.get().expect("APs not started");
        for entry in &map[1..] {
            let index = entry.cpu_id.as_usize();
            let stack = ap_stack(index).expect("no stack for an AP");
            assert_eq!(stack.top() - stack.bottom(), AP_STACK_SIZE);
            vmm::assert_guarded(&stack);
            let rsp = status[index].rsp.load(Ordering::Acquire);
            assert!(stack.bottom().as_u64() <= rsp && rsp < stack.top().as_u64(), "CPU {index} RSP {rsp:#x} off-stack");
            for other in (1..map.len()).filter(|&o| o != index).filter_map(ap_stack) {
                assert!(other.top() <= stack.guard() || other.guard() >= stack.top(), "AP stacks overlap");
            }
        }
    }

    #[test_case]
    fn trampoline_memory_is_low_and_not_owned_by_llfree() {
        let low = LOW_MEMORY.get().expect("trampoline memory not reserved");
        let page = low.trampoline.as_u64();
        assert!(page < TRAMPOLINE_LIMIT && page != 0 && page % 4096 == 0, "bad trampoline page {page:#x}");
        let frames = get_frame_allocator();
        for addr in core::iter::once(page).chain(low.tables.iter().map(|t| t.as_u64())) {
            assert!(addr < 1 << 32 && addr != 0 && addr % 4096 == 0, "bad transition table {addr:#x}");
            assert!(!frames.is_free(PhysAddr::new(addr)), "LLFree can hand out {addr:#x}");
        }
        // The pages are distinct.
        let mut all =
            [page, low.tables[0].as_u64(), low.tables[1].as_u64(), low.tables[2].as_u64(), low.tables[3].as_u64()];
        all.sort_unstable();
        assert!(all.windows(2).all(|w| w[0] != w[1]));
    }
}
