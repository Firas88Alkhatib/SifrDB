use core::{
    arch::asm,
    mem::offset_of,
    sync::atomic::{AtomicU64, Ordering},
};

use spin::Once;
use x86_64::{
    registers::control::Cr2,
    structures::idt::{EntryOptions, InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode},
};

use super::{
    gdt::{KERNEL_CODE_SELECTOR, ist},
    get_cpu_id,
    lapic::{end_of_interrupt, read_lapic_error_status_register},
    per_cpu::PerCPU,
};

// Vector 33 (formerly a scheduler yield vector) and 35 (formerly an xHCI MSI-X vector) are free: no scheduler or USB
// driver exists. Keep the numbers below stable.
pub const TIMER_VECTOR: u8 = 32;
pub const APIC_ERROR_VECTOR: u8 = 34;
/// Wakeup IPI of the cross-core call mailbox (`smp::call`). Priority class 3, above the timer and APIC error vectors.
pub const CALL_VECTOR: u8 = 0x30;
/// Doorbell IPI of the reactor (`reactor`): wakes a core that announced it is about to sleep, when a remote wake or a
/// mesh message arrives for it. Priority class 3, like `CALL_VECTOR`.
pub const WAKE_VECTOR: u8 = 0x31;
/// Device interrupts (ADR 0009): every NIC receive queue's MSI-X entry targets its owner core with this vector, armed
/// only while that core sleeps. The handler only counts and EOIs; the woken reactor polls. Priority class 3.
pub const DEVICE_VECTOR: u8 = 0x32;

pub const SPURIOUS_VECTOR: u8 = 255;

/// Test-only vectors (lib unit-test binary): self-IPI with and without EOI, and a one-shot timer. Priority class 4,
/// above the timer (2) and APIC error (2) vectors.
#[cfg(test)]
pub const TEST_IPI_VECTOR: u8 = 0x40;
#[cfg(test)]
pub const TEST_IPI_NO_EOI_VECTOR: u8 = 0x41;
#[cfg(test)]
pub const TEST_TIMER_VECTOR: u8 = 0x42;

static IDT: Once<InterruptDescriptorTable> = Once::new();

/// Signals end-of-interrupt to this core's LAPIC. Call it once, at the end of a LAPIC-delivered interrupt handler.
///
/// # Safety
///
/// `per_cpu_init` has run on this core; true in any LAPIC interrupt handler (see `lapic::end_of_interrupt`).
#[inline(always)]
pub unsafe fn eoi() {
    // SAFETY: forwarded from the caller.
    unsafe { end_of_interrupt() }
}

/// Points a gate at `gdt::KERNEL_CODE_SELECTOR` instead of the CS that happened to be loaded while the IDT was built
/// (`set_handler_fn` copies the current CS). The trampoline's, the bootloader's and every core's own GDT have a 64-bit
/// code segment there, so the gate is valid on an AP before `per_cpu_init` loads its GDT.
fn kernel_cs(options: &mut EntryOptions) {
    // SAFETY: `KERNEL_CODE_SELECTOR` is a 64-bit ring-0 code segment in every GDT any core loads (see above).
    unsafe { options.set_code_selector(KERNEL_CODE_SELECTOR) };
}

pub fn get_idt() -> &'static InterruptDescriptorTable {
    IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        // 0 = Divide Error
        // triggered when the CPU executes a division instruction with divisor zero or
        // when the quotient ( the result of a division ) cannot be represented in the destination register.
        kernel_cs(idt.divide_error.set_handler_fn(divide_error_handler));
        // 1 = Debug
        // triggered by CPU debug features such as single-stepping, hardware breakpoints,
        // or watchpoints used for low-level debugging.
        kernel_cs(idt.debug.set_handler_fn(debug_handler));
        // 2 = Non-Maskable Interrupt (NMI):
        // A high-priority hardware interrupt that cannot be disabled or ignored by the CPU;
        // used for critical hardware errors (e.g. memory corruption or watchdog events).
        // SAFETY: `ist::NMI` is a valid IST slot that `Gdt::new` fills with a dedicated stack in every core's TSS, and no
        // other vector uses it, so a nested exception never reuses a stack still in use.
        kernel_cs(unsafe { idt.non_maskable_interrupt.set_handler_fn(nmi_handler).set_stack_index(ist::NMI) });
        // 3 = Breakpoint
        kernel_cs(idt.breakpoint.set_handler_fn(breakpoint_handler));
        // 4 = Overflow:
        // Occurs when the result of an arithmetic operation is too large to fit in
        // the destination register (signed arithmetic overflow exception).
        // example :
        // let x: i8 = 100; let y = x + 50; // overflow in i8 max value 127
        kernel_cs(idt.overflow.set_handler_fn(overflow_handler));
        // 5 = Bound Range Exceeded
        // legacy exception triggered by the obsolete BOUND instruction when
        // an index is outside predefined bounds.
        kernel_cs(idt.bound_range_exceeded.set_handler_fn(bound_range_handler));
        // 6 = Invalid Opcode
        // CPU attempted to execute an undefined or unsupported instruction.
        // Indicates corrupted code, invalid memory execution, or unsupported CPU features.
        kernel_cs(idt.invalid_opcode.set_handler_fn(invalid_opcode_handler));
        // 7 = Device Not Available
        // triggered when executing FPU(Floating-point unit)/SIMD instructions while the CPU has not enabled or
        // loaded floating-point state (used for lazy FPU context switching).
        kernel_cs(idt.device_not_available.set_handler_fn(device_not_available_handler));
        // 8 = Double Fault
        // SAFETY: `ist::DOUBLE_FAULT` is a valid IST slot that `Gdt::new` fills with a dedicated stack in every core's
        // TSS, and no other vector uses it. Using IST prevents triple faults when the double fault occurs due to kernel
        // stack overflow.
        kernel_cs(unsafe { idt.double_fault.set_handler_fn(double_fault_handler).set_stack_index(ist::DOUBLE_FAULT) });
        // 9 = Coprocessor Segment Overrun (legacy, rarely used), ignored in rust-x86_64 crate

        // 10 = Invalid TSS
        // triggered when the CPU attempts to use a Task State Segment for stack
        // or privilege switching, but the TSS or its descriptor is invalid or misconfigured.
        kernel_cs(idt.invalid_tss.set_handler_fn(invalid_tss_handler));
        // 11 = Segment Not Present
        // triggered when the CPU attempts to use a segment selector whose descriptor is
        // invalid or marked as not present in the GDT/LDT.
        kernel_cs(idt.segment_not_present.set_handler_fn(segment_not_present_handler));
        // 12 = Stack Segment Fault
        // triggered when the CPU attempts to use or switch to a stack segment (SS) that is invalid,
        // not present, or violates protection rules during stack operations or privilege transitions.
        // This is a low-level kernel integrity error, not a normal application bug.
        kernel_cs(idt.stack_segment_fault.set_handler_fn(stack_segment_fault_handler));
        // 13 = General Protection Fault
        // triggered when the CPU detects a protection violation that does not fall into a more
        // specific exception category (e.g., invalid segment usage, privilege violation,
        //or descriptor table error).
        kernel_cs(idt.general_protection_fault.set_handler_fn(general_protection_fault_handler));
        // 14 = Page Fault
        // triggered when the CPU cannot translate a virtual address or when memory access violates
        // paging permissions (read/write/execute or user/supervisor rules).
        kernel_cs(idt.page_fault.set_handler_fn(page_fault_handler));

        // 15 = Reserved and should not assign handler to it, as per Intel manuals.
        // If this vector is triggered, it indicates a serious CPU error or misconfiguration.

        // 16 = x87 Floating-Point Exception
        // triggered when the legacy x87 FPU detects an invalid arithmetic operation such as
        // division by zero, overflow, or invalid stack state.
        kernel_cs(idt.x87_floating_point.set_handler_fn(x87_floating_point_handler));
        // 17 = Alignment Check
        // mostly unused in modern operating systems.
        // triggered when the CPU detects misaligned memory access while alignment checking is
        // enabled (AC flag set), typically used for debugging or strict memory alignment enforcement.
        kernel_cs(idt.alignment_check.set_handler_fn(alignment_check_handler));
        // 18 = Machine Check (fatal hardware error)
        // one of the most serious CPU exceptions
        // triggered when the CPU detects a fatal or serious hardware error
        // (CPU, cache, memory, or bus corruption) reported via Machine Check Architecture.
        // SAFETY: `ist::MACHINE_CHECK` is a valid IST slot that `Gdt::new` fills with a dedicated stack in every core's
        // TSS, and no other vector uses it.
        kernel_cs(unsafe {
            idt.machine_check.set_handler_fn(machine_check_handler).set_stack_index(ist::MACHINE_CHECK)
        });
        // 19 = SIMD Floating-Point Exception (SSE/AVX)
        // triggered when SSE/AVX vector floating-point operations produce errors such as
        // divide-by-zero, overflow, or invalid arithmetic under enabled exception masks.
        kernel_cs(idt.simd_floating_point.set_handler_fn(simd_floating_point_handler));
        // 20 = Virtualization Exception
        // triggered by hardware virtualization (VT-x/AMD-V) events such as VM exits or
        // invalid virtualization control state requiring hypervisor handling.
        kernel_cs(idt.virtualization.set_handler_fn(virtualization_handler));

        // 21–29 = Reserved
        // These vectors are reserved by Intel and should not be used. If triggered, they indicate a serious CPU error or
        // misconfiguration.

        // 30 = Security Exception
        // triggered when CPU-enforced security mechanisms (SMEP, SMAP, CET, etc.) detect
        // a violation of hardware-level protection rules.
        kernel_cs(idt.security_exception.set_handler_fn(security_exception_handler));

        // 31 = Reserved and should not assign handler to it, as per Intel manuals.

        // APIC / IRQs start at vector 32.

        // 32 LAPIC timer: masked until `LapicState::arm_oneshot` arms it.
        kernel_cs(idt[TIMER_VECTOR].set_handler_fn(timer_interrupt_handler));
        // 34 APIC Error vector
        kernel_cs(idt[APIC_ERROR_VECTOR].set_handler_fn(apic_error_interrupt_handler));
        // 48 cross-core call wakeup
        kernel_cs(idt[CALL_VECTOR].set_handler_fn(call_ipi_handler));
        // 49 reactor doorbell
        kernel_cs(idt[WAKE_VECTOR].set_handler_fn(wake_ipi_handler));
        kernel_cs(idt[DEVICE_VECTOR].set_handler_fn(device_interrupt_handler));

        #[cfg(test)]
        {
            kernel_cs(idt[TEST_IPI_VECTOR].set_handler_fn(test_ipi_handler));
            kernel_cs(idt[TEST_IPI_NO_EOI_VECTOR].set_handler_fn(test_ipi_no_eoi_handler));
            kernel_cs(idt[TEST_TIMER_VECTOR].set_handler_fn(test_timer_handler));
        }

        // 255 spurious vector
        kernel_cs(idt[SPURIOUS_VECTOR].set_handler_fn(spurious_interrupt_handler));
        idt
    })
}

// Fatal exceptions panic with what they know (CPU, error code, CR2, stack frame) instead of halting: the normal kernel
// prints the panic and halts, and a test binary reports a failure and exits QEMU instead of timing out.

extern "x86-interrupt" fn divide_error_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: DIVIDE ERROR on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn debug_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: DEBUG on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn nmi_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: NON-MASKABLE INTERRUPT on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

/// Number of `#BP` exceptions handled since boot (all cores). Lets tests check the handler really ran.
pub static BREAKPOINT_COUNT: AtomicU64 = AtomicU64::new(0);

/// `int3` is not fatal: count it, log it and return to the instruction after it.
extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    BREAKPOINT_COUNT.fetch_add(1, Ordering::Relaxed);
    error!("EXCEPTION: BREAKPOINT");
    error!("CPU ID: {}", get_cpu_id());
    error!("{:#?}", stack_frame);
}

extern "x86-interrupt" fn overflow_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: OVERFLOW on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn bound_range_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: BOUND RANGE EXCEEDED on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn invalid_opcode_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: INVALID OPCODE on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn device_not_available_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: DEVICE NOT AVAILABLE (FPU/SIMD) on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn double_fault_handler(stack_frame: InterruptStackFrame, error_code: u64) -> ! {
    panic!("EXCEPTION: DOUBLE FAULT on CPU {}\nError code: {:#x}\n{:#?}", get_cpu_id(), error_code, stack_frame);
}

extern "x86-interrupt" fn invalid_tss_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    panic!("EXCEPTION: INVALID TSS on CPU {}\nError code: {:#x}\n{:#?}", get_cpu_id(), error_code, stack_frame);
}

extern "x86-interrupt" fn segment_not_present_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    panic!("EXCEPTION: SEGMENT NOT PRESENT on CPU {}\nError code: {:#x}\n{:#?}", get_cpu_id(), error_code, stack_frame);
}

extern "x86-interrupt" fn stack_segment_fault_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    panic!("EXCEPTION: STACK SEGMENT FAULT on CPU {}\nError code: {:#x}\n{:#?}", get_cpu_id(), error_code, stack_frame);
}

extern "x86-interrupt" fn general_protection_fault_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    panic!(
        "EXCEPTION: GENERAL PROTECTION FAULT on CPU {}\nError code: {:#x}\n{:#?}",
        get_cpu_id(),
        error_code,
        stack_frame
    );
}

extern "x86-interrupt" fn page_fault_handler(stack_frame: InterruptStackFrame, error_code: PageFaultErrorCode) {
    panic!(
        "EXCEPTION: PAGE FAULT on CPU {}\nAccessed address (CR2): {:?}\nError code: {:?}\n{:#?}",
        get_cpu_id(),
        Cr2::read(),
        error_code,
        stack_frame
    );
}

extern "x86-interrupt" fn x87_floating_point_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: x87 FLOATING POINT ERROR on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn alignment_check_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    panic!("EXCEPTION: ALIGNMENT CHECK on CPU {}\nError code: {:#x}\n{:#?}", get_cpu_id(), error_code, stack_frame);
}

extern "x86-interrupt" fn machine_check_handler(stack_frame: InterruptStackFrame) -> ! {
    panic!("EXCEPTION: MACHINE CHECK (HARDWARE FAILURE) on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn simd_floating_point_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: SIMD FLOATING POINT ERROR on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn virtualization_handler(stack_frame: InterruptStackFrame) {
    panic!("EXCEPTION: VIRTUALIZATION on CPU {}\n{:#?}", get_cpu_id(), stack_frame);
}

extern "x86-interrupt" fn security_exception_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    panic!("EXCEPTION: SECURITY EXCEPTION on CPU {}\nError code: {:#x}\n{:#?}", get_cpu_id(), error_code, stack_frame);
}

/// Counts the interrupt on this core and retires it. No callback: the interrupt only ends the reactor's `hlt`, and
/// its run loop then expires the due timers (and whoever else armed the timer polls the count or the clock).
extern "x86-interrupt" fn timer_interrupt_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: LAPIC interrupts are delivered only after `per_cpu_init` (it enables interrupts last), so GS points at
    // this core's `PerCPU`, and EOI is valid.
    unsafe {
        // One unlocked GS-relative add: only this core writes the counter (see `PerCPU::timer_interrupts`).
        asm!(
            "add qword ptr gs:[{offset}], 1",
            offset = const offset_of!(PerCPU, timer_interrupts),
            options(nostack),
        );
        eoi();
    }
}

/// Only wakes the core from `hlt` (the idle loop in `smp::call` then reads its mailbox), counts the IPI on this core
/// and retires it. The call itself runs outside the handler, with interrupts enabled.
extern "x86-interrupt" fn call_ipi_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: LAPIC interrupts are delivered only after `per_cpu_init` (it enables interrupts last), so GS points at
    // this core's `PerCPU`, and EOI is valid.
    unsafe {
        // One unlocked GS-relative add: only this core writes the counter (see `PerCPU::call_ipis`).
        asm!(
            "add qword ptr gs:[{offset}], 1",
            offset = const offset_of!(PerCPU, call_ipis),
            options(nostack),
        );
        eoi();
    }
}

/// Only wakes the core from `hlt` (the reactor's run loop then finds the work), counts the IPI on this core and retires
/// it.
extern "x86-interrupt" fn wake_ipi_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: LAPIC interrupts are delivered only after `per_cpu_init` (it enables interrupts last), so GS points at
    // this core's `PerCPU`, and EOI is valid.
    unsafe {
        // One unlocked GS-relative add: only this core writes the counter (see `PerCPU::wake_ipis`).
        asm!(
            "add qword ptr gs:[{offset}], 1",
            offset = const offset_of!(PerCPU, wake_ipis),
            options(nostack),
        );
        eoi();
    }
}

/// A device's MSI-X (`DEVICE_VECTOR`): only wakes the core from `hlt` (its reactor then polls the device), counts it
/// on this core and retires it. Also harmless when it arrives after the reactor suppressed the device's interrupts
/// again (one already decided by the device): a count and an EOI.
extern "x86-interrupt" fn device_interrupt_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: an MSI-X entry is aimed at a core only by that core's reactor (the device poll's `arm`), after its
    // `per_cpu_init`, so GS points at this core's `PerCPU`, and EOI is valid (an MSI is LAPIC-delivered, edge).
    unsafe {
        // One unlocked GS-relative add: only this core writes the counter (see `PerCPU::device_irqs`).
        asm!(
            "add qword ptr gs:[{offset}], 1",
            offset = const offset_of!(PerCPU, device_irqs),
            options(nostack),
        );
        eoi();
    }
}

extern "x86-interrupt" fn apic_error_interrupt_handler(_stack_frame: InterruptStackFrame) {
    // SAFETY: LAPIC interrupts are delivered only after `per_cpu_init` ran on this core.
    let esr = unsafe { read_lapic_error_status_register() };
    error!("APIC error: ESR = {:#x}", esr);
    error!("CPU ID: {}", get_cpu_id());
    // SAFETY: as above.
    unsafe { eoi() };
}

#[cfg(test)]
static TEST_IPI_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TEST_IPI_NO_EOI_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TEST_TIMER_COUNT: AtomicU64 = AtomicU64::new(0);
/// `time::now()` in nanoseconds when `test_timer_handler` last ran.
#[cfg(test)]
static TEST_TIMER_FIRED_AT: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub fn test_ipi_count() -> u64 {
    TEST_IPI_COUNT.load(Ordering::SeqCst)
}

#[cfg(test)]
pub fn test_ipi_no_eoi_count() -> u64 {
    TEST_IPI_NO_EOI_COUNT.load(Ordering::SeqCst)
}

/// (times `test_timer_handler` ran, `time::now()` at the last run).
#[cfg(test)]
pub fn test_timer_fired() -> (u64, crate::time::Instant) {
    let count = TEST_TIMER_COUNT.load(Ordering::SeqCst);
    (count, crate::time::Instant::from_nanos(TEST_TIMER_FIRED_AT.load(Ordering::SeqCst)))
}

#[cfg(test)]
extern "x86-interrupt" fn test_ipi_handler(_stack_frame: InterruptStackFrame) {
    TEST_IPI_COUNT.fetch_add(1, Ordering::SeqCst);
    // SAFETY: tests run after `per_cpu_init`.
    unsafe { eoi() };
}

/// Deliberately leaves the vector in service (no EOI); the test retires it with `end_of_interrupt`.
#[cfg(test)]
extern "x86-interrupt" fn test_ipi_no_eoi_handler(_stack_frame: InterruptStackFrame) {
    TEST_IPI_NO_EOI_COUNT.fetch_add(1, Ordering::SeqCst);
}

#[cfg(test)]
extern "x86-interrupt" fn test_timer_handler(_stack_frame: InterruptStackFrame) {
    TEST_TIMER_FIRED_AT.store(crate::time::now().as_nanos(), Ordering::SeqCst);
    TEST_TIMER_COUNT.fetch_add(1, Ordering::SeqCst);
    // SAFETY: tests run after `per_cpu_init`.
    unsafe { eoi() };
}

// A spurious interrupt is an interrupt that gets signaled even though no real
// hardware interrupt happened.This can happen due to electrical noise,
// race conditions in the interrupt controller, interrupt being acknowledged at the wrong time,
// hardware quirks in older PIC systems etc..
// We must handle it, otherwise we might get double faults, or triple faults if the spurious
// interrupt happens while handling another interrupt.
extern "x86-interrupt" fn spurious_interrupt_handler(_stack_frame: InterruptStackFrame) {
    info!("[lapic] spurious interrupt");
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{Ordering, compiler_fence};

    use super::BREAKPOINT_COUNT;
    use crate::cpu::smp::call::run_on;

    #[test_case]
    fn breakpoint_returns_and_execution_continues() {
        // `int3()` is declared `nomem`, so without a fence the compiler could merge the counter loads across it.
        let before = BREAKPOINT_COUNT.load(Ordering::Relaxed);
        compiler_fence(Ordering::SeqCst);
        x86_64::instructions::interrupts::int3();
        compiler_fence(Ordering::SeqCst);
        // Reaching this line means the handler returned to the instruction after `int3`.
        assert_eq!(BREAKPOINT_COUNT.load(Ordering::Relaxed), before + 1, "the breakpoint handler did not run once");
        compiler_fence(Ordering::SeqCst);
        x86_64::instructions::interrupts::int3();
        compiler_fence(Ordering::SeqCst);
        assert_eq!(BREAKPOINT_COUNT.load(Ordering::Relaxed), before + 2);
    }

    /// Every present gate of the loaded IDT (read through IDTR, as the CPU sees it) names the kernel code selector, not
    /// whatever CS was loaded while the table was built. On every core.
    #[test_case]
    fn every_idt_gate_uses_the_kernel_code_selector_on_every_core() {
        fn check(_: usize) -> u64 {
            let idtr = x86_64::instructions::tables::sidt();
            let (base, limit) = (idtr.base, idtr.limit);
            assert_eq!(base, x86_64::VirtAddr::from_ptr(super::get_idt()), "IDTR is not the kernel's IDT");
            let gates = (usize::from(limit) + 1) / 16;
            assert_eq!(gates, 256);
            let mut present = 0;
            for gate in 0..gates {
                let words = base.as_ptr::<u16>().wrapping_add(gate * 8);
                // SAFETY: IDTR covers 256 16-byte gates of the live, static IDT; word 1 is the selector, word 2 the
                // type/attribute word (bit 15 = present).
                let (selector, attributes) = unsafe { (words.add(1).read_volatile(), words.add(2).read_volatile()) };
                if attributes & (1 << 15) != 0 {
                    present += 1;
                    assert_eq!(selector, super::KERNEL_CODE_SELECTOR.0, "gate {gate} uses selector {selector:#x}");
                }
            }
            assert!(present > 20, "only {present} present gates");
            present
        }
        let mut cores = 0;
        crate::cpu::smp::call::run_on_all(check, 0, |_, _| cores += 1).expect("run_on_all failed");
        assert!(cores >= 2, "no APs: the test is vacuous");
    }

    /// An exception on an AP goes through that AP's IDT: `int3` returns there, the AP reports which core it ran on,
    /// and the AP still answers the next call.
    #[test_case]
    fn breakpoint_on_an_ap_returns_and_the_ap_keeps_serving() {
        fn breakpoint(_: usize) -> u64 {
            let before = BREAKPOINT_COUNT.load(Ordering::Relaxed);
            compiler_fence(Ordering::SeqCst);
            x86_64::instructions::interrupts::int3();
            compiler_fence(Ordering::SeqCst);
            assert!(BREAKPOINT_COUNT.load(Ordering::Relaxed) > before, "the breakpoint handler did not run");
            crate::cpu::get_cpu_id() as u64
        }
        let cpus = crate::cpu::CPU_MAP.get().expect("CPU map").len();
        assert!(cpus >= 2, "no APs: the test is vacuous");
        for cpu in 1..cpus {
            let before = BREAKPOINT_COUNT.load(Ordering::Relaxed);
            assert_eq!(run_on(cpu, breakpoint, 0), Ok(cpu as u64));
            assert_eq!(BREAKPOINT_COUNT.load(Ordering::Relaxed), before + 1);
            assert_eq!(run_on(cpu, |x| x as u64 + 1, 41), Ok(42), "CPU {cpu} stopped answering after int3");
        }
    }
}
