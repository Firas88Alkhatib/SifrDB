use core::sync::atomic::{AtomicU64, Ordering};

use spin::Once;
use x86_64::{
    instructions::interrupts::without_interrupts,
    registers::control::Cr2,
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode},
};

use super::{gdt::ist, get_cpu_id, lapic::read_lapic_error_status_register, per_cpu::get_cpu_info};

pub const TIMER_VECTOR: u8 = 32;
pub const YILED_VECTOR: u8 = 33;
pub const APIC_ERROR_VECTOR: u8 = 34;
pub const XHCI_MSIX_VECTOR: u8 = 35;

pub const SPURIOUS_VECTOR: u8 = 255;

static IDT: Once<InterruptDescriptorTable> = Once::new();

pub fn eoi() {
    unsafe { get_cpu_info().lapic.end_of_interrupt() };
}

// macro_rules! context_stub {
//     ($handler:path) => {{
//          const _: extern "C" fn(&mut TaskContext) = $handler;
//         #[unsafe(naked)]
//         extern "C" fn stub() {
//             core::arch::naked_asm!(
//                 "push r15", "push r14", "push r13", "push r12", "push r11", "push r10", "push r9", "push r8",
//                 "push rbp", "push rdi", "push rsi", "push rdx", "push rcx", "push rbx", "push rax",

//                 "mov rdi, rsp",
//                 "cld",
//                 "call {h}",

//                 "pop rax", "pop rbx", "pop rcx", "pop rdx", "pop rsi", "pop rdi", "pop rbp",
//                 "pop r8", "pop r9", "pop r10", "pop r11", "pop r12", "pop r13", "pop r14", "pop r15",

//                 "iretq",
//                 h = sym $handler,
//             );
//         }
//         x86_64::VirtAddr::from_ptr(stub as extern "C" fn() as *const ())
//     }};
// }

pub fn get_idt() -> &'static InterruptDescriptorTable {
    IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        // 0 = Divide Error
        // triggered when the CPU executes a division instruction with divisor zero or
        // when the quotient ( the result of a division ) cannot be represented in the destination register.
        idt.divide_error.set_handler_fn(divide_error_handler);
        // 1 = Debug
        // triggered by CPU debug features such as single-stepping, hardware breakpoints,
        // or watchpoints used for low-level debugging.
        idt.debug.set_handler_fn(debug_handler);
        // 2 = Non-Maskable Interrupt (NMI):
        // A high-priority hardware interrupt that cannot be disabled or ignored by the CPU;
        // used for critical hardware errors (e.g. memory corruption or watchdog events).
        unsafe { idt.non_maskable_interrupt.set_handler_fn(nmi_handler).set_stack_index(ist::NMI as u16) };
        // 3 = Breakpoint
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        // 4 = Overflow:
        // Occurs when the result of an arithmetic operation is too large to fit in
        // the destination register (signed arithmetic overflow exception).
        // example :
        // let x: i8 = 100; let y = x + 50; // overflow in i8 max value 127
        idt.overflow.set_handler_fn(overflow_handler);
        // 5 = Bound Range Exceeded
        // legacy exception triggered by the obsolete BOUND instruction when
        // an index is outside predefined bounds.
        idt.bound_range_exceeded.set_handler_fn(bound_range_handler);
        // 6 = Invalid Opcode
        // CPU attempted to execute an undefined or unsupported instruction.
        // Indicates corrupted code, invalid memory execution, or unsupported CPU features.
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        // 7 = Device Not Available
        // triggered when executing FPU(Floating-point unit)/SIMD instructions while the CPU has not enabled or
        // loaded floating-point state (used for lazy FPU context switching).
        idt.device_not_available.set_handler_fn(device_not_available_handler);
        // 8 = Double Fault
        // SAFETY: DOUBLE_FAULT_IST_INDEX (0) is a valid IST index pointing to
        // the dedicated stack allocated in gdt.rs. Using IST prevents triple
        // faults when the double fault occurs due to kernel stack overflow.
        unsafe { idt.double_fault.set_handler_fn(double_fault_handler).set_stack_index(ist::DOUBLE_FAULT as u16) };
        // 9 = Coprocessor Segment Overrun (legacy, rarely used), ignored in rust-x86_64 crate

        // 10 = Invalid TSS
        // triggered when the CPU attempts to use a Task State Segment for stack
        // or privilege switching, but the TSS or its descriptor is invalid or misconfigured.
        idt.invalid_tss.set_handler_fn(invalid_tss_handler);
        // 11 = Segment Not Present
        // triggered when the CPU attempts to use a segment selector whose descriptor is
        // invalid or marked as not present in the GDT/LDT.
        idt.segment_not_present.set_handler_fn(segment_not_present_handler);
        // 12 = Stack Segment Fault
        // triggered when the CPU attempts to use or switch to a stack segment (SS) that is invalid,
        // not present, or violates protection rules during stack operations or privilege transitions.
        // This is a low-level kernel integrity error, not a normal application bug.
        idt.stack_segment_fault.set_handler_fn(stack_segment_fault_handler);
        // 13 = General Protection Fault
        // triggered when the CPU detects a protection violation that does not fall into a more
        // specific exception category (e.g., invalid segment usage, privilege violation,
        //or descriptor table error).
        idt.general_protection_fault.set_handler_fn(general_protection_fault_handler);
        // 14 = Page Fault
        // triggered when the CPU cannot translate a virtual address or when memory access violates
        // paging permissions (read/write/execute or user/supervisor rules).
        idt.page_fault.set_handler_fn(page_fault_handler);

        // 15 = Reserved and should not assign handler to it, as per Intel manuals.
        // If this vector is triggered, it indicates a serious CPU error or misconfiguration.

        // 16 = x87 Floating-Point Exception
        // triggered when the legacy x87 FPU detects an invalid arithmetic operation such as
        // division by zero, overflow, or invalid stack state.
        idt.x87_floating_point.set_handler_fn(x87_floating_point_handler);
        // 17 = Alignment Check
        // mostly unused in modern operating systems.
        // triggered when the CPU detects misaligned memory access while alignment checking is
        // enabled (AC flag set), typically used for debugging or strict memory alignment enforcement.
        idt.alignment_check.set_handler_fn(alignment_check_handler);
        // 18 = Machine Check (fatal hardware error)
        // one of the most serious CPU exceptions
        // triggered when the CPU detects a fatal or serious hardware error
        // (CPU, cache, memory, or bus corruption) reported via Machine Check Architecture.
        unsafe { idt.machine_check.set_handler_fn(machine_check_handler).set_stack_index(ist::MACHINE_CHECK as u16) };
        // 19 = SIMD Floating-Point Exception (SSE/AVX)
        // triggered when SSE/AVX vector floating-point operations produce errors such as
        // divide-by-zero, overflow, or invalid arithmetic under enabled exception masks.
        idt.simd_floating_point.set_handler_fn(simd_floating_point_handler);
        // 20 = Virtualization Exception
        // triggered by hardware virtualization (VT-x/AMD-V) events such as VM exits or
        // invalid virtualization control state requiring hypervisor handling.
        idt.virtualization.set_handler_fn(virtualization_handler);

        // 21–29 = Reserved
        // These vectors are reserved by Intel and should not be used. If triggered, they indicate a serious CPU error or
        // misconfiguration.

        // 30 = Security Exception
        // triggered when CPU-enforced security mechanisms (SMEP, SMAP, CET, etc.) detect
        // a violation of hardware-level protection rules.
        idt.security_exception.set_handler_fn(security_exception_handler);

        // 31 = Reserved and should not assign handler to it, as per Intel manuals.

        // APIC / IRQs start at vector 32.

        // The timer and yield handlers are special cases because we need to save the cpu context of the current task,
        // so using x86-interrupt ABI is not suitable. Instead, we manually save/restore registers.

        // 32 Lapic timer
        // unsafe { idt[TIMER_VECTOR].set_handler_addr(context_stub!(timer_interrupt_handler)) };
        // // 33 Yield interrupt vector, when a task voluntarily yields the CPU to allow other tasks to run, sleep or block waiting for events etc..
        // unsafe { idt[YILED_VECTOR].set_handler_addr(context_stub!(yield_interrupt_handler)) };
        // 34 APIC Error vector
        idt[APIC_ERROR_VECTOR].set_handler_fn(apic_error_interrupt_handler);

        // 255 spurious vector
        idt[SPURIOUS_VECTOR].set_handler_fn(spurious_interrupt_handler);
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

extern "x86-interrupt" fn apic_error_interrupt_handler(_stack_frame: InterruptStackFrame) {
    let esr = read_lapic_error_status_register();
    error!("APIC error: ESR = {:#x}", esr);
    error!("CPU ID: {}", get_cpu_id());
    eoi();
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

// extern "C" fn timer_interrupt_handler(task_context: &mut TaskContext) {
//     // Acknowledge the interrupt first so the LAPIC can deliver the next one.
//     eoi();
//     get_cpu_info().scheduler.on_timer_interrupt(task_context);
// }

// extern "C" fn yield_interrupt_handler(task_context: &mut TaskContext) {
//     // yield interrupt is not LAPIC interrupt so no need for end of interrupt
//     // Also we need to disable interrupts to prevent timer interrupts during yiled processing
//     without_interrupts(|| get_cpu_info().scheduler.on_yield_interrupt(task_context));
// }

#[cfg(test)]
mod tests {
    use core::sync::atomic::{Ordering, compiler_fence};

    use super::BREAKPOINT_COUNT;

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
}
