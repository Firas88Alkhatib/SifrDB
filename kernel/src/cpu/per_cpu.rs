use alloc::boxed::Box;
use core::{
    cell::{Cell, UnsafeCell},
    mem::offset_of,
    sync::atomic::AtomicU64,
};

use x86_64::{
    VirtAddr,
    instructions::interrupts::{self, without_interrupts},
};

use crate::cpu::{
    CpuID,
    gdt::Gdt,
    get_cpu_id_by_lapic_id, get_gs_base,
    idt::get_idt,
    lapic::{LapicRegs, LapicState, new_lapic},
    set_gs_base,
};

/// One core's data, reached through GS. Written only by its own core; `align(64)` keeps it off other cores' cache
/// lines.
#[repr(C, align(64))]
pub struct PerCPU {
    /// Must stay the first field: `get_cpu_id` reads it at `gs:[0]`.
    pub id: CpuID,
    /// x2APIC or xAPIC, decided once in `per_cpu_init`. `lapic::end_of_interrupt` reads it with one GS-relative load
    /// (`offset_of!`), so it must not change after `per_cpu_init`.
    pub lapic_regs: LapicRegs,
    /// LAPIC timer interrupts (`TIMER_VECTOR`) handled on this core. The handler bumps it with one unlocked
    /// GS-relative `add` (only this core writes it); the aligned 8-byte store is single-copy atomic on x86, so any
    /// core may `load` it. An `AtomicU64` so those reads are atomic on the Rust side.
    pub timer_interrupts: AtomicU64,
    /// Cross-core call wakeup IPIs (`CALL_VECTOR`, `smp::call`) handled on this core; bumped like `timer_interrupts`.
    pub call_ipis: AtomicU64,
    /// Reactor doorbell IPIs (`WAKE_VECTOR`) handled on this core; bumped like `timer_interrupts`.
    pub wake_ipis: AtomicU64,
    /// Device interrupts (`DEVICE_VECTOR`: a NIC queue's MSI-X while this core sleeps, ADR 0009) handled on this
    /// core; bumped like `timer_interrupts`.
    pub device_irqs: AtomicU64,
    pub gdt: &'static Gdt,
    /// Mutable LAPIC state; only through `with_local_apic`.
    lapic: UnsafeCell<LapicState>,
    /// Debug builds: set while `with_local_apic` lends out `lapic`, to catch re-entry.
    #[cfg(debug_assertions)]
    lapic_borrowed: Cell<bool>,
    /// This core's ring-mesh handle set (`mesh`), null until `mesh::init` hands it over. Set once, by this core, during
    /// `mesh::init`; read by `mesh::send`/`poll` with one GS-relative load (`offset_of!`).
    pub(crate) mesh: Cell<*const crate::mesh::LocalMesh>,
    /// This core's reactor (`reactor`), null until `reactor::init` builds it. Set once, by this core; read with one
    /// GS-relative load (`offset_of!`).
    pub(crate) reactor: Cell<*const crate::reactor::Reactor>,
    /// This core's DMA buffer pools (`memory::dma`), null until `dma::init` builds them. Set once, by this core; read
    /// with one GS-relative load (`offset_of!`).
    pub(crate) dma: Cell<*const crate::memory::dma::CorePools>,
}

// The GS-relative accesses (`get_cpu_id`, `lapic::current_regs`, the timer handler) hard-code these layouts.
const _: () = assert!(offset_of!(PerCPU, id) == 0);
const _: () = assert!(offset_of!(PerCPU, lapic_regs) == 8);
const _: () = assert!(offset_of!(PerCPU, timer_interrupts) % 8 == 0);
const _: () = assert!(offset_of!(PerCPU, call_ipis) % 8 == 0);
const _: () = assert!(offset_of!(PerCPU, mesh) % 8 == 0 && size_of::<Cell<*const crate::mesh::LocalMesh>>() == 8);
const _: () = assert!(offset_of!(PerCPU, wake_ipis) % 8 == 0);
const _: () = assert!(offset_of!(PerCPU, device_irqs) % 8 == 0);
const _: () = assert!(offset_of!(PerCPU, reactor) % 8 == 0 && size_of::<Cell<*const crate::reactor::Reactor>>() == 8);
const _: () = assert!(offset_of!(PerCPU, dma) % 8 == 0 && size_of::<Cell<*const crate::memory::dma::CorePools>>() == 8);

/// Brings up this core's per-CPU state: IDT, LAPIC (mode decided here, once), GDT/TSS, GS; enables interrupts.
///
/// Runs once on every core: on the BSP from `init`, on each AP from `smp::ap_entry`, possibly at the same time as
/// other cores. Call with interrupts disabled and GS pointing at this core's `CpuEntry` (`set_cpu_id`): the heap's
/// per-core state and LLFree's per-core reservation are picked by `get_cpu_id`. Everything shared it touches is safe
/// to use concurrently: the IDT (a `Once`, built by the BSP and only loaded here), the heap and LLFree, the kernel
/// stack allocator (`vmm`, behind a lock), and the LAPIC MMIO address (a `Once`). The LAPIC timer frequency is global
/// and calibrated once on the BSP (`time::init_lapic_timer`), never here.
pub fn per_cpu_init() -> Result<(), &'static str> {
    // First, so an exception during the rest is reported instead of triple-faulting (an AP starts with no IDT). The
    // gates name `gdt::KERNEL_CODE_SELECTOR`, a 64-bit code segment in the bootloader's and the AP trampoline's GDT too,
    // so delivery works before `gdt.load()`; the handlers only read `get_cpu_id`, which works with GS on the
    // `CpuEntry`. The IST vectors (NMI, double fault, machine check) stay fatal until `gdt.load()`: there is no TSS
    // (TR) to take their stacks from yet.
    get_idt().load();
    let lapic = new_lapic()?;
    let lapic_regs = lapic.regs();
    let cpu_id = get_cpu_id_by_lapic_id(super::current_apic_id().ok_or("CPUID reports no APIC ID")?)
        .ok_or("Failed to get CPU id")?;

    let gdt = Gdt::new()?;
    gdt.load();

    let static_per_cpu = Box::leak(Box::new(PerCPU {
        id: cpu_id,
        lapic_regs,
        timer_interrupts: AtomicU64::new(0),
        call_ipis: AtomicU64::new(0),
        wake_ipis: AtomicU64::new(0),
        device_irqs: AtomicU64::new(0),
        gdt,
        lapic: UnsafeCell::new(lapic),
        #[cfg(debug_assertions)]
        lapic_borrowed: Cell::new(false),
        mesh: Cell::new(core::ptr::null()),
        reactor: Cell::new(core::ptr::null()),
        dma: Cell::new(core::ptr::null()),
    }));
    set_gs_base(VirtAddr::from_ptr(static_per_cpu));

    interrupts::enable();
    Ok(())
}

/// This core's `PerCPU`. Shared (`&`), never `&mut`: interrupt handlers on the same core may call this while ordinary
/// code holds the reference, so a `&mut` here would alias. The mutable part is behind `with_local_apic`.
///
/// # Safety
///
/// Only after `per_cpu_init` has run on the calling core. Before that, GS points at this core's `CpuEntry`, which is
/// smaller than `PerCPU`, so the returned reference would cover memory that isn't a `PerCPU`.
pub unsafe fn get_cpu_info() -> &'static PerCPU {
    let base = get_gs_base();
    // SAFETY: the caller guarantees `per_cpu_init` ran on this core, so GS base points at this core's leaked `PerCPU`,
    // which lives forever. Its plain fields are never mutated after it is published; the rest is atomics and an
    // `UnsafeCell`, so any number of shared references (including from interrupt handlers) is fine.
    unsafe { &*base.as_ptr::<PerCPU>() }
}

/// Runs `f` with this core's mutable LAPIC state (the `x2apic` crate's `&mut self` operations, timer arming,
/// self-IPIs), with interrupts disabled for the whole call. The borrow can't outlive `f`, and `LapicState` is `!Send`
/// and `!Sync`, so it stays on this core.
///
/// # Safety
///
/// - `per_cpu_init` has run on the calling core.
/// - `f` does not call `with_local_apic` again (that would create a second `&mut`). Debug builds panic on re-entry.
pub unsafe fn with_local_apic<R>(f: impl FnOnce(&mut LapicState) -> R) -> R {
    without_interrupts(|| {
        // SAFETY: the caller guarantees `per_cpu_init` ran on this core.
        let cpu = unsafe { get_cpu_info() };
        #[cfg(debug_assertions)]
        assert!(!cpu.lapic_borrowed.replace(true), "with_local_apic re-entered on this core");
        // SAFETY: interrupts are off, so no handler on this core can reach the cell; the caller guarantees no nested
        // call; other cores never touch this core's `PerCPU.lapic`. So this is the only reference while `f` runs.
        let result = f(unsafe { &mut *cpu.lapic.get() });
        #[cfg(debug_assertions)]
        cpu.lapic_borrowed.set(false);
        result
    })
}
