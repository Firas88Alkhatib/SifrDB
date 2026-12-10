//! Starting the application processors (roadmap 1.2): INIT-SIPI-SIPI, one AP at a time, into the real-mode
//! trampoline (`trampoline.rs`), each on its own guarded stack. In 1.2 an AP only points GS at its CPU-map entry,
//! records its APIC ID and halts; per-core init (GDT/TSS/IDT/LAPIC) on APs is roadmap 1.3.
//!
//! Startup sequence (Intel SDM Vol. 3A, "MP Initialization Example"; Linux `wakeup_secondary_cpu_via_init`): INIT
//! (level assert, no de-assert: modern CPUs ignore it), wait 10 ms, STARTUP with the trampoline page number, wait
//! 200 µs, a second STARTUP only if the AP has not signalled yet, then wait up to `AP_TIMEOUT` for `ready`. KVM does
//! not need the delays, TCG and real hardware do. In xAPIC mode `LapicState::write_icr` waits for the delivery status
//! to clear after each write, so the next write never overlaps a pending one.

pub mod trampoline;

use alloc::{boxed::Box, vec::Vec};
use core::{
    arch::asm,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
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
    cpu::{CPU_MAP, CpuID, current_apic_id, per_cpu::with_local_apic, set_cpu_id},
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

const IA32_PAT_MSR: u32 = 0x277;

/// Physical memory reserved for the trampoline before LLFree takes the rest.
struct LowMemory {
    trampoline: PhysAddr,
    /// Transition page tables: level 4, 3, 2, 1.
    tables: [PhysAddr; 4],
}

static LOW_MEMORY: Once<LowMemory> = Once::new();

/// What each AP reports about itself. Written once by its own AP before it sets `ready`, read by others after; one
/// cache line each, so APs never write the same line.
#[repr(C, align(64))]
pub struct ApStatus {
    /// The AP's APIC ID from CPUID (0 until it reports).
    apic_id: AtomicU32,
    /// RSP in `ap_entry`, to check the AP really runs on its own stack.
    rsp: AtomicU64,
}

/// Indexed by CPU index (entry 0, the BSP, stays empty).
static AP_STATUS: Once<Box<[ApStatus]>> = Once::new();
/// The AP stacks, indexed by CPU index − 1.
static AP_STACKS: Once<Vec<GuardedStack>> = Once::new();

/// Takes the trampoline page (the lowest free page below `TRAMPOLINE_LIMIT`, never page 0) and the transition page
/// tables (the highest free pages below 4 GiB, sparing low memory) from the boot allocator. Call before `memory::init`, so LLFree never owns them; they stay reserved forever (the
/// trampoline's GDT is in that page and the APs keep using it until roadmap 1.3).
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

/// Starts every AP in the CPU map, one at a time, and waits until each one reports from Rust. Call once on the BSP,
/// after `per_cpu_init` (it sends IPIs through this core's LAPIC) and `time::init` (delays).
pub fn start_aps() -> Result<(), &'static str> {
    let low = LOW_MEMORY.get().ok_or("AP trampoline memory not reserved")?;
    let map = CPU_MAP.get().ok_or("CPU map not initialized")?;
    let started_at = time::now();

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

    AP_STATUS
        .call_once(|| map.iter().map(|_| ApStatus { apic_id: AtomicU32::new(0), rsp: AtomicU64::new(0) }).collect());
    let mut stacks = Vec::with_capacity(map.len().saturating_sub(1));
    for entry in &map[1..] {
        let stack = vmm::alloc_stack(AP_STACK_SIZE)?;
        // SAFETY: `params` is the installed block; the previous AP (if any) signalled `ready`, after which it no longer
        // reads the block, and this AP is not started yet.
        unsafe { trampoline::prepare(params, entry.cpu_id.as_usize(), stack.top()) };
        stacks.push(stack);
        start_one(entry.apic_id, vector, params)?;
    }
    let count = stacks.len();
    AP_STACKS.call_once(|| stacks);

    let elapsed = time::now() - started_at;
    info!(
        "smp: {} APs started in {}.{:03} ms (trampoline at {:#x})",
        count,
        elapsed.as_millis(),
        elapsed.subsec_micros() % 1000,
        low.trampoline.as_u64()
    );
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
/// transition page tables (which share the kernel's mappings). Switches to the kernel's CR3, points GS at its CPU-map
/// entry, reports its APIC ID and halts (per-core init is roadmap 1.3).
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
    let status = AP_STATUS.get().and_then(|s| s.get(index));
    if let (Ok(()), Some(status), Some(apic_id)) = (set_cpu_id(CpuID::new(index)), status, current_apic_id()) {
        status.apic_id.store(apic_id, Ordering::Relaxed);
        status.rsp.store(rsp, Ordering::Relaxed);
        // SAFETY: `ready` is in the installed parameter block (see `start_one`).
        unsafe { flag(&raw mut (*params).ready) }.store(1, Ordering::Release);
    }
    // Without `ready` the BSP times out and fails the boot.
    loop {
        // SAFETY: halting with interrupts off only waits for NMI/INIT/SIPI; this core has no IDT yet (roadmap 1.3).
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}

#[cfg(test)]
/// The APIC ID AP `cpu_index` reported, if it did (`None` for the BSP, index 0).
pub fn reported_apic_id(cpu_index: usize) -> Option<u32> {
    let status = AP_STATUS.get()?.get(cpu_index)?;
    // `rsp` is never 0 once the AP reported (it is an address in the kernel stack region).
    (status.rsp.load(Ordering::Acquire) != 0).then(|| status.apic_id.load(Ordering::Relaxed))
}

#[cfg(test)]
/// The stack of AP `cpu_index` (≥ 1).
pub fn ap_stack(cpu_index: usize) -> Option<GuardedStack> {
    AP_STACKS.get()?.get(cpu_index.checked_sub(1)?).copied()
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::Ordering;

    use x86_64::PhysAddr;

    use super::{AP_STACK_SIZE, AP_STATUS, LOW_MEMORY, TRAMPOLINE_LIMIT, ap_stack, reported_apic_id};
    use crate::{
        cpu::CPU_MAP,
        memory::{frame_allocator::get_frame_allocator, vmm},
    };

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
