//! The AP trampoline: real mode → 32-bit protected mode → long mode, then a call into `ap_entry`.
//!
//! The code below is assembled into the kernel image but never runs there: `install` copies it to the start of a 4 KiB
//! page below 0xA0000 (the SIPI vector is that page number), followed by a [`TrampolineParams`] block at
//! [`PARAMS_OFFSET`]. An AP starts in real mode with CS = page >> 4 and IP = 0, so the code only uses offsets inside
//! the page: DS-relative in real mode, `%ebx`/`%rbx` (the page's physical address) afterwards. Absolute values that
//! depend on the page (the GDT base, far-jump targets) are written into the parameter block by the BSP.
//!
//! Paging: in 32-bit mode CR3 can only hold a 32-bit address, and the page must be identity-mapped (and executable)
//! when CR0.PG turns on. The bootloader's level-4 table may lie above 4 GiB and does not map low memory. So the AP first
//! uses a transition table set (`build_transition_tables`, frames below 4 GiB): a copy of the active level-4 table
//! that shares every kernel mapping, plus an identity mapping of the trampoline page. The 64-bit stub reloads GDTR
//! with the GDT's address in the physical-memory window (so it stays reachable under the kernel's CR3), sets the
//! stack and calls `ap_entry`, which switches to the kernel's own CR3 first.
//!
//! Sequence (Intel SDM Vol. 3A, "Initializing IA-32e Mode"; Linux `arch/x86/realmode/rm/trampoline_64.S`): `lgdtl`,
//! CR0.PE, far jump to 32-bit code; CR4 (PAE and the BSP's bits that are legal before paging), CR3, IA32_EFER (LME,
//! NXE, ...), IA32_PAT, CR0 (PG, WP, ...); far jump to a 64-bit code segment.

use core::{
    arch::global_asm,
    mem::{offset_of, size_of},
    ptr,
};

use x86_64::{PhysAddr, VirtAddr, structures::paging::PageTableFlags};

use crate::memory::mapping::phys_to_virt_mut;

/// Where the parameter block starts inside the trampoline page. The code must end before it (checked in `install`).
pub const PARAMS_OFFSET: usize = 0x800;
/// The trampoline page size; the parameter block must end inside it.
pub const PAGE_SIZE: usize = 4096;

/// GDT used by the trampoline (and by the AP until `per_cpu_init` loads its own): null, 64-bit code (0x08), flat data
/// (0x10), 32-bit flat code (0x18). The 64-bit code segment is at 0x08 as in the kernel's own GDT (and the
/// bootloader's), because the IDT gates name 0x08 (`gdt::KERNEL_CODE_SELECTOR`): an exception on an AP before
/// `per_cpu_init` loads the AP's GDT is then delivered through a valid long-mode code segment. The IST vectors (NMI,
/// double fault, machine check) stay fatal until then: there is no TSS (TR) to take their stacks from.
const GDT: [u64; 4] = [0, 0x00AF_9A00_0000_FFFF, 0x00CF_9200_0000_FFFF, 0x00CF_9A00_0000_FFFF];
const CODE64_SELECTOR: u16 = 0x08;
const CODE32_SELECTOR: u16 = 0x18;
const _: () = assert!(CODE64_SELECTOR == crate::cpu::gdt::KERNEL_CODE_SELECTOR.0);

/// The operand of `lgdt` starts at `limit` (offset 6): a 16-bit limit followed by the base (32-bit operand size reads 4
/// bytes of it, 64-bit mode 8).
#[repr(C)]
#[derive(Clone, Copy)]
struct DtPtr {
    _pad: [u16; 3],
    limit: u16,
    base: u64,
}

/// `m16:32` operand of an indirect far jump: offset, then selector.
#[repr(C)]
#[derive(Clone, Copy)]
struct FarPtr {
    offset: u32,
    selector: u16,
    _pad: u16,
}

/// The parameter block at `PARAMS_OFFSET` in the trampoline page. The assembly reads it at the offsets below
/// (`offset_of!`), so the layout is `repr(C)` and checked at compile time.
#[repr(C, align(64))]
pub struct TrampolineParams {
    gdt: [u64; 4],
    /// GDTR for 16/32-bit mode: physical base of `gdt`.
    gdtr_phys: DtPtr,
    /// GDTR for 64-bit mode: base of `gdt` in the physical-memory window, valid under the kernel's CR3.
    gdtr_virt: DtPtr,
    far32: FarPtr,
    far64: FarPtr,
    /// Level-4 table used while switching modes. Below 4 GiB (loaded from 32-bit code).
    transition_cr3: u64,
    cr0: u64,
    /// CR4 loaded before paging: the BSP's CR4 without the bits that are illegal at that point (PCIDE, CET).
    cr4_early: u64,
    /// The BSP's full CR4, loaded in 64-bit mode.
    cr4: u64,
    /// The BSP's IA32_EFER (LME, NXE, ...) without the read-only LMA bit.
    efer: u64,
    pat: u64,
    /// The kernel's CR3, loaded by `ap_entry`.
    pub kernel_cr3: u64,
    /// Initial RSP for the AP (16-byte aligned; the `call` into `ap_entry` leaves RSP + 8 aligned, as SysV wants).
    stack_top: u64,
    /// Address of `ap_entry` (`extern "sysv64" fn(cpu_index: u64, params: *mut TrampolineParams) -> !`).
    entry: u64,
    cpu_index: u64,
    /// Address of this block in the physical-memory window, passed to `ap_entry`.
    params_virt: u64,
    /// Set to 1 by the trampoline's first instructions (real mode): the AP woke up, so a second SIPI is not needed.
    pub started: u32,
    /// Set to 1 by `ap_entry` (release) once it has recorded its APIC ID and no longer reads this block; the BSP waits
    /// for it (acquire) before reusing the block for the next AP.
    pub ready: u32,
}

const _: () = assert!(PARAMS_OFFSET + size_of::<TrampolineParams>() <= PAGE_SIZE);
const _: () = assert!(PARAMS_OFFSET % 64 == 0);
const _: () = assert!(offset_of!(DtPtr, limit) == 6 && offset_of!(DtPtr, base) == 8);

/// Page-relative offsets of the parameter fields, as the assembly uses them.
const fn param(offset: usize) -> usize {
    PARAMS_OFFSET + offset
}

global_asm!(
    ".pushsection .text.sifrdb_ap_trampoline, \"ax\", @progbits",
    ".globl sifrdb_ap_trampoline_start",
    ".globl sifrdb_ap_trampoline_pm32",
    ".globl sifrdb_ap_trampoline_lm64",
    ".globl sifrdb_ap_trampoline_end",
    // Real mode: CS = page >> 4, IP = 0, interrupts off.
    ".code16",
    "sifrdb_ap_trampoline_start:",
    "    cli",
    "    cld",
    "    mov %cs, %ax",
    "    mov %ax, %ds",
    "    movl $1, {started}",
    // %ebx = physical address of the page, used as the base from here on.
    "    xor %ebx, %ebx",
    "    mov %cs, %bx",
    "    shl $4, %ebx",
    "    lgdtl {gdtr_phys}",
    "    mov %cr0, %eax",
    "    or $1, %eax",
    "    mov %eax, %cr0",
    "    ljmpl *{far32}",
    // 32-bit protected mode, flat segments, no paging.
    ".code32",
    "sifrdb_ap_trampoline_pm32:",
    "    mov $0x10, %ax",
    "    mov %ax, %ds",
    "    mov %ax, %es",
    "    mov %ax, %ss",
    "    mov %ax, %fs",
    "    mov %ax, %gs",
    "    mov {cr4_early}(%ebx), %eax",
    "    mov %eax, %cr4",
    "    mov {transition_cr3}(%ebx), %eax",
    "    mov %eax, %cr3",
    "    mov $0xC0000080, %ecx",
    "    mov {efer}(%ebx), %eax",
    "    mov {efer}+4(%ebx), %edx",
    "    wrmsr",
    "    mov $0x277, %ecx",
    "    mov {pat}(%ebx), %eax",
    "    mov {pat}+4(%ebx), %edx",
    "    wrmsr",
    // PG on: from here the CPU is in compatibility mode, fetching through the transition tables (identity page).
    "    mov {cr0}(%ebx), %eax",
    "    mov %eax, %cr0",
    "    ljmpl *{far64}(%ebx)",
    // 64-bit mode, still at the identity address.
    ".code64",
    "sifrdb_ap_trampoline_lm64:",
    "    mov %ebx, %ebx",
    "    lgdt {gdtr_virt}(%rbx)",
    "    mov {cr4}(%rbx), %rax",
    "    mov %rax, %cr4",
    "    mov {stack_top}(%rbx), %rsp",
    "    mov {cpu_index}(%rbx), %rdi",
    "    mov {params_virt}(%rbx), %rsi",
    "    mov {entry}(%rbx), %rax",
    "    call *%rax",
    "2:  cli",
    "    hlt",
    "    jmp 2b",
    "sifrdb_ap_trampoline_end:",
    ".popsection",
    started = const param(offset_of!(TrampolineParams, started)),
    gdtr_phys = const param(offset_of!(TrampolineParams, gdtr_phys) + 6),
    gdtr_virt = const param(offset_of!(TrampolineParams, gdtr_virt) + 6),
    far32 = const param(offset_of!(TrampolineParams, far32)),
    far64 = const param(offset_of!(TrampolineParams, far64)),
    transition_cr3 = const param(offset_of!(TrampolineParams, transition_cr3)),
    cr0 = const param(offset_of!(TrampolineParams, cr0)),
    cr4_early = const param(offset_of!(TrampolineParams, cr4_early)),
    cr4 = const param(offset_of!(TrampolineParams, cr4)),
    efer = const param(offset_of!(TrampolineParams, efer)),
    pat = const param(offset_of!(TrampolineParams, pat)),
    stack_top = const param(offset_of!(TrampolineParams, stack_top)),
    entry = const param(offset_of!(TrampolineParams, entry)),
    cpu_index = const param(offset_of!(TrampolineParams, cpu_index)),
    params_virt = const param(offset_of!(TrampolineParams, params_virt)),
    options(att_syntax),
);

unsafe extern "C" {
    static sifrdb_ap_trampoline_start: u8;
    static sifrdb_ap_trampoline_pm32: u8;
    static sifrdb_ap_trampoline_lm64: u8;
    static sifrdb_ap_trampoline_end: u8;
}

/// Offset of a trampoline label from its start.
fn label_offset(label: *const u8) -> u32 {
    (label as usize - (&raw const sifrdb_ap_trampoline_start) as usize) as u32
}

/// The assembled trampoline code.
fn code() -> &'static [u8] {
    let start = &raw const sifrdb_ap_trampoline_start;
    let len = (&raw const sifrdb_ap_trampoline_end) as usize - start as usize;
    // SAFETY: both symbols are in the same section (`global_asm!` above), `end` after `start`; the bytes are the
    // assembled code, part of the kernel image and never written.
    unsafe { core::slice::from_raw_parts(start, len) }
}

/// What the BSP copies into every AP (registers and addresses that are the same for all of them).
pub struct BspState {
    pub cr0: u64,
    pub cr4: u64,
    pub efer: u64,
    pub pat: u64,
    pub kernel_cr3: u64,
    pub entry: u64,
}

/// CR4 bits that can't be set before long mode is active: PCIDE (bit 17, #GP outside IA-32e mode) and CET (bit 23,
/// needs CR0.WP). CR4.PAE (bit 5) must be set before paging is enabled.
const CR4_LATE_BITS: u64 = (1 << 17) | (1 << 23);
const CR4_PAE: u64 = 1 << 5;
const EFER_LMA: u64 = 1 << 10;
const EFER_LME: u64 = 1 << 8;

/// Copies the code into `page` and fills the parameter block's fixed part. Returns the block (through the
/// physical-memory window) for the per-AP fields.
///
/// # Safety
///
/// `page` is a 4 KiB page below 1 MiB that nothing else uses, and no AP runs the trampoline while this writes it.
pub unsafe fn install(
    page: PhysAddr,
    transition_cr3: PhysAddr,
    bsp: &BspState,
) -> Result<*mut TrampolineParams, &'static str> {
    let code = code();
    if code.len() > PARAMS_OFFSET {
        return Err("AP trampoline code overlaps its parameter block");
    }
    let page_u32 = u32::try_from(page.as_u64()).map_err(|_| "trampoline page above 4 GiB")?;
    let transition_cr3 = u32::try_from(transition_cr3.as_u64()).map_err(|_| "transition CR3 above 4 GiB")?;
    let base = phys_to_virt_mut::<u8>(page);
    let params = phys_to_virt_mut::<TrampolineParams>(page + PARAMS_OFFSET as u64);
    let gdt_phys = page.as_u64() + (PARAMS_OFFSET + offset_of!(TrampolineParams, gdt)) as u64;
    let gdt_limit = (size_of::<[u64; 4]>() - 1) as u16;
    let value = TrampolineParams {
        gdt: GDT,
        gdtr_phys: DtPtr { _pad: [0; 3], limit: gdt_limit, base: gdt_phys },
        gdtr_virt: DtPtr {
            _pad: [0; 3],
            limit: gdt_limit,
            base: VirtAddr::from_ptr(params).as_u64() + offset_of!(TrampolineParams, gdt) as u64,
        },
        far32: FarPtr {
            offset: page_u32 + label_offset(&raw const sifrdb_ap_trampoline_pm32),
            selector: CODE32_SELECTOR,
            _pad: 0,
        },
        far64: FarPtr {
            offset: page_u32 + label_offset(&raw const sifrdb_ap_trampoline_lm64),
            selector: CODE64_SELECTOR,
            _pad: 0,
        },
        transition_cr3: u64::from(transition_cr3),
        cr0: bsp.cr0,
        cr4_early: (bsp.cr4 & !CR4_LATE_BITS) | CR4_PAE,
        cr4: bsp.cr4,
        efer: (bsp.efer & !EFER_LMA) | EFER_LME,
        pat: bsp.pat,
        kernel_cr3: bsp.kernel_cr3,
        stack_top: 0,
        entry: bsp.entry,
        cpu_index: 0,
        params_virt: VirtAddr::from_ptr(params).as_u64(),
        started: 0,
        ready: 0,
    };
    // SAFETY: the caller guarantees `page` is ours and idle; it is mapped through the physical-memory window. The code
    // fits before `PARAMS_OFFSET` (checked) and the block fits in the page (compile-time assert); the block's address
    // is 64-byte aligned (page + 0x800).
    unsafe {
        ptr::write_bytes(base, 0, PAGE_SIZE);
        ptr::copy_nonoverlapping(code.as_ptr(), base, code.len());
        ptr::write_volatile(params, value);
    }
    Ok(params)
}

/// Sets the per-AP fields and clears the flags before the next INIT-SIPI-SIPI.
///
/// # Safety
///
/// `params` came from `install`, and no AP is running the trampoline.
pub unsafe fn prepare(params: *mut TrampolineParams, cpu_index: usize, stack_top: VirtAddr) {
    // SAFETY: the caller guarantees `params` is the installed block and no AP reads it concurrently.
    unsafe {
        ptr::write_volatile(&raw mut (*params).stack_top, stack_top.as_u64());
        ptr::write_volatile(&raw mut (*params).cpu_index, cpu_index as u64);
        ptr::write_volatile(&raw mut (*params).started, 0);
        ptr::write_volatile(&raw mut (*params).ready, 0);
    }
}

/// Builds the transition page tables in `frames` ([level 4, 3, 2, 1], below 4 GiB): each level is a copy of the active
/// table at that level on the path to `page` (so every other mapping, in particular the kernel image, stacks and the
/// physical-memory window, is shared), with the path entries pointing at the next copy and the last one identity-mapping `page` (present,
/// writable, executable, kernel only). Returns the level-4 table's address (the transition CR3).
///
/// # Safety
///
/// `frames` are 4 KiB frames nobody else uses; `active_l4` is the active level-4 table. Only this core edits page tables
/// meanwhile.
pub unsafe fn build_transition_tables(
    frames: [PhysAddr; 4],
    page: PhysAddr,
    active_l4: PhysAddr,
) -> Result<PhysAddr, &'static str> {
    let va = page.as_u64();
    let indices = [(va >> 39) & 0x1FF, (va >> 30) & 0x1FF, (va >> 21) & 0x1FF, (va >> 12) & 0x1FF];
    let link = (PageTableFlags::PRESENT | PageTableFlags::WRITABLE).bits();
    let mut source = Some(active_l4);
    for level in 0..4 {
        let dst = phys_to_virt_mut::<[u64; 512]>(frames[level]);
        // SAFETY: the caller guarantees `frames[level]` is ours; `source` is a page table of the active hierarchy
        // (read only). Both are mapped through the physical-memory window.
        unsafe {
            match source {
                Some(src) => ptr::copy_nonoverlapping(phys_to_virt_mut::<[u64; 512]>(src), dst, 1),
                None => ptr::write_bytes(dst, 0, 1),
            }
        }
        let index = indices[level] as usize;
        // SAFETY: as above; `index` < 512.
        let entry = unsafe { &mut (*dst)[index] };
        if level == 3 {
            *entry = page.as_u64() | link;
        } else {
            let present = *entry & PageTableFlags::PRESENT.bits() != 0;
            if present && *entry & PageTableFlags::HUGE_PAGE.bits() != 0 {
                return Err("the trampoline page lies in a huge-page mapping");
            }
            source = present.then(|| PhysAddr::new(*entry & 0x000F_FFFF_FFFF_F000));
            *entry = frames[level + 1].as_u64() | link;
        }
    }
    Ok(frames[0])
}

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::{PARAMS_OFFSET, TrampolineParams, code, label_offset};

    #[test_case]
    fn code_fits_before_the_parameter_block() {
        let code = code();
        assert!(!code.is_empty() && code.len() <= PARAMS_OFFSET, "trampoline is {} bytes", code.len());
        // The first instruction is `cli` (0xFA): what the AP executes at IP = 0.
        assert_eq!(code[0], 0xFA);
        let pm32 = label_offset(&raw const super::sifrdb_ap_trampoline_pm32) as usize;
        let lm64 = label_offset(&raw const super::sifrdb_ap_trampoline_lm64) as usize;
        assert!(0 < pm32 && pm32 < lm64 && lm64 < code.len());
    }

    #[test_case]
    fn parameter_layout_matches_the_assembly() {
        // The assembly reads 32-bit halves of these and the 8-byte GDT entries; keep them naturally aligned.
        for offset in [
            offset_of!(TrampolineParams, gdt),
            offset_of!(TrampolineParams, transition_cr3),
            offset_of!(TrampolineParams, efer),
            offset_of!(TrampolineParams, pat),
            offset_of!(TrampolineParams, stack_top),
            offset_of!(TrampolineParams, entry),
        ] {
            assert_eq!(offset % 8, 0);
        }
        assert_eq!(offset_of!(TrampolineParams, ready) % 4, 0);
    }
}
