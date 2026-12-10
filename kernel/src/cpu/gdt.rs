use alloc::boxed::Box;
use x86_64::{
    instructions::tables::load_tss,
    registers::segmentation::{self, Segment},
    structures::{
        gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector},
        tss::TaskStateSegment,
    },
};

use crate::memory::vmm::{self, GuardedStack};

/// The kernel code selector (GDT entry 1, ring 0). Every IDT gate names it explicitly, and the bootloader's GDT, the AP
/// trampoline's GDT and `Gdt::new` all put a 64-bit code segment there, so an exception is delivered correctly whichever
/// of them is loaded.
pub const KERNEL_CODE_SELECTOR: SegmentSelector = SegmentSelector::new(1, x86_64::PrivilegeLevel::Ring0);

/// Interrupt Stack Table slots in the TSS. The IDT entries must use the same index (`set_stack_index`).
pub mod ist {
    pub const NMI: u16 = 0;
    pub const DOUBLE_FAULT: u16 = 1;
    pub const MACHINE_CHECK: u16 = 2;
    /// The slots `Gdt::new` fills.
    pub const USED: [u16; 3] = [NMI, DOUBLE_FAULT, MACHINE_CHECK];
}

/// Size of each IST stack. Each one has an unmapped guard page below it (`memory::vmm`), so an overflow (e.g. while
/// formatting a panic) faults instead of silently corrupting memory.
pub const IST_STACK_SIZE: u64 = 16 * 1024;

/// Ring 0 only: SifrDB has no userspace, so there are no user segments (and no SYSCALL/SYSRET, whose STAR layout would
/// need them). Layout: 0 null, 1 kernel code (0x08), 2 kernel data (0x10), 3-4 TSS (0x18; a 64-bit TSS descriptor takes
/// two slots).
#[derive(Debug)]
pub struct SegmentSelectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub tss_sel: SegmentSelector,
}

#[repr(align(4096))]
#[derive(Debug)]
pub struct Gdt {
    table: GlobalDescriptorTable,
    tss: TaskStateSegment,
    selectors: SegmentSelectors,
}

impl Gdt {
    pub fn new() -> Result<&'static Self, &'static str> {
        // Move to the heap first: the TSS descriptor stores the TSS's address, so the TSS must already be at
        // its final location when the descriptor is created.
        let gdt = Box::leak(Box::new(Self {
            table: GlobalDescriptorTable::new(),
            tss: TaskStateSegment::new(),
            selectors: SegmentSelectors {
                kernel_code: SegmentSelector::NULL,
                kernel_data: SegmentSelector::NULL,
                tss_sel: SegmentSelector::NULL,
            },
        }));

        // Dedicated stacks for exceptions that can arrive while the current stack is unusable.
        for slot in ist::USED {
            gdt.tss.interrupt_stack_table[slot as usize] = vmm::alloc_stack(IST_STACK_SIZE)?.top();
        }

        let kernel_code = gdt.table.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.table.append(Descriptor::kernel_data_segment());
        // SAFETY: `gdt` is leaked, so the TSS stays valid at this address forever and is never moved.
        let tss_sel = gdt.table.append(unsafe { Descriptor::tss_segment_unchecked(&raw const gdt.tss) });
        if kernel_code != KERNEL_CODE_SELECTOR {
            return Err("the kernel code segment is not at KERNEL_CODE_SELECTOR");
        }
        gdt.selectors = SegmentSelectors { kernel_code, kernel_data, tss_sel };

        Ok(gdt)
    }

    /// The guarded stack in IST `slot` (one of `ist::USED`), rebuilt from the top stored in the TSS.
    pub fn ist_stack(&self, slot: u16) -> GuardedStack {
        let top = self.tss.interrupt_stack_table[usize::from(slot)];
        GuardedStack::from_top(top, IST_STACK_SIZE)
    }
    pub fn load(&'static self) {
        self.table.load();
        // SAFETY: `self` is `'static`, so the loaded table outlives its use. The selectors index this table's kernel
        // code/data descriptors (ring 0, matching the current CPL) and its TSS descriptor, which is not yet busy
        // because each core loads its own freshly built table exactly once.
        unsafe {
            segmentation::CS::set_reg(self.selectors.kernel_code);
            segmentation::SS::set_reg(self.selectors.kernel_data);
            segmentation::DS::set_reg(self.selectors.kernel_data);
            segmentation::ES::set_reg(self.selectors.kernel_data);
            // FS/GS are not reloaded: in long mode their bases come from MSRs (`set_gs_base`), not the descriptor.
            load_tss(self.selectors.tss_sel);
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::ptr::read_volatile;

    use x86_64::{
        PrivilegeLevel, VirtAddr,
        instructions::tables::sgdt,
        registers::segmentation::{CS, DS, ES, SS, Segment},
        structures::gdt::SegmentSelector,
    };

    use super::{Gdt, ist};
    use crate::cpu::{
        per_cpu::{PerCPU, get_cpu_info},
        smp::call::run_on_all,
    };

    fn cpu_info() -> &'static PerCPU {
        // SAFETY: tests run on the BSP after `init` (which runs `per_cpu_init` on every core), or on an AP through
        // `run_on`/`run_on_all`, which only reach APs that finished `per_cpu_init`.
        unsafe { get_cpu_info() }
    }

    /// Task register (selector of the loaded TSS).
    fn read_tr() -> SegmentSelector {
        let tr: u16;
        // SAFETY: `str` only reads the task register into a general-purpose register.
        unsafe { core::arch::asm!("str {0:x}", out(reg) tr, options(nomem, nostack, preserves_flags)) };
        SegmentSelector(tr)
    }

    /// Ring 0 only (no user segments): kernel code 0x08, kernel data 0x10, TSS 0x18, all loaded by `per_cpu_init`.
    fn check_segment_and_task_registers() {
        let selectors = &cpu_info().gdt.selectors;
        assert_eq!(selectors.kernel_code, SegmentSelector::new(1, PrivilegeLevel::Ring0));
        assert_eq!(selectors.kernel_data, SegmentSelector::new(2, PrivilegeLevel::Ring0));
        assert_eq!(selectors.tss_sel, SegmentSelector::new(3, PrivilegeLevel::Ring0));

        assert_eq!(CS::get_reg(), selectors.kernel_code);
        assert_eq!(SS::get_reg(), selectors.kernel_data);
        assert_eq!(DS::get_reg(), selectors.kernel_data);
        assert_eq!(ES::get_reg(), selectors.kernel_data);
        assert_eq!(read_tr(), selectors.tss_sel);
    }

    #[test_case]
    fn segment_registers_and_task_register_use_this_cores_gdt() {
        check_segment_and_task_registers();
    }

    /// Checks what the CPU actually uses: GDTR points at this core's table, and the descriptor `ltr` loaded points at
    /// this core's TSS (so the IST checks inspect the TSS the CPU will use).
    fn check_gdtr_and_loaded_tss_descriptor() {
        let gdt = cpu_info().gdt;
        // `DescriptorTablePointer` is packed: copy the fields out instead of referencing them.
        let gdtr = sgdt();
        let (gdtr_base, gdtr_limit) = (gdtr.base, gdtr.limit);
        assert_eq!(gdtr_base, VirtAddr::from_ptr(gdt.table.entries().as_ptr()), "GDTR base is not this core's GDT");
        // null, kernel code, kernel data, TSS (two slots).
        assert_eq!(gdtr_limit, 5 * 8 - 1);

        let index = usize::from(gdt.selectors.tss_sel.index());
        let descriptor = gdtr_base.as_ptr::<u64>().wrapping_add(index);
        // SAFETY: GDTR covers 5 entries (checked above) and the 16-byte TSS descriptor occupies entries 3 and 4, so
        // both qwords are inside this core's live, leaked GDT.
        let (low, high) = unsafe { (read_volatile(descriptor), read_volatile(descriptor.add(1))) };
        let base = ((low >> 16) & 0xFF_FFFF) | (((low >> 56) & 0xFF) << 24) | ((high & 0xFFFF_FFFF) << 32);
        assert_eq!(base, &raw const gdt.tss as u64, "the TSS descriptor does not point at this core's TSS");
        // Type 0xB = 64-bit TSS, busy: set by `ltr`, so this is the descriptor the task register loaded.
        assert_eq!((low >> 40) & 0xF, 0xB, "the TSS descriptor is not busy");
    }

    #[test_case]
    fn gdtr_and_loaded_tss_descriptor_are_this_cores() {
        check_gdtr_and_loaded_tss_descriptor();
    }

    #[test_case]
    fn ist_stacks_are_set() {
        let tss = &cpu_info().gdt.tss;
        for slot in ist::USED {
            let top = tss.interrupt_stack_table[slot as usize];
            assert!(!top.is_null(), "IST slot {slot} has no stack");
            assert!(top.is_aligned(16u64), "IST slot {slot} stack top is not 16-byte aligned");
        }
    }

    /// Each IST stack is mapped writable and NX, with an unmapped guard page right below it, and no two share pages.
    fn check_ist_stacks_have_guard_pages() {
        let gdt = cpu_info().gdt;
        for slot in ist::USED {
            let stack = gdt.ist_stack(slot);
            assert_eq!(stack.top() - stack.bottom(), super::IST_STACK_SIZE);
            crate::memory::vmm::assert_guarded(&stack);
            for other in ist::USED.into_iter().filter(|&o| o != slot).map(|o| gdt.ist_stack(o)) {
                assert!(other.top() <= stack.guard() || other.guard() >= stack.top(), "IST stacks overlap");
            }
        }
    }

    #[test_case]
    fn ist_stacks_have_guard_pages() {
        check_ist_stacks_have_guard_pages();
    }

    /// On every core (through `run_on_all`): the checks above hold for that core's own GDT and TSS, and no two cores
    /// share a GDT, a TSS or an IST stack.
    #[test_case]
    fn every_core_has_its_own_gdt_tss_and_guarded_ist_stacks() {
        fn check(_: usize) -> u64 {
            check_segment_and_task_registers();
            check_gdtr_and_loaded_tss_descriptor();
            check_ist_stacks_have_guard_pages();
            cpu_info().gdt as *const Gdt as u64
        }
        let mut gdts = Vec::new();
        run_on_all(check, 0, |_, gdt| gdts.push(gdt)).expect("run_on_all failed");
        assert!(gdts.len() >= 2, "no APs: the test is vacuous");
        let mut sorted = gdts.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), gdts.len(), "two cores share a GDT/TSS");
        // IST stacks of different cores don't overlap either.
        let stacks: Vec<_> = gdts
            .iter()
            .flat_map(|&g| {
                // SAFETY: each address is a core's leaked, live `Gdt` (returned above); only read here.
                let gdt = unsafe { &*(g as *const Gdt) };
                ist::USED.map(|slot| gdt.ist_stack(slot))
            })
            .collect();
        for (i, a) in stacks.iter().enumerate() {
            for b in &stacks[i + 1..] {
                assert!(a.top() <= b.guard() || b.top() <= a.guard(), "IST stacks {a:?} and {b:?} overlap");
            }
        }
    }
}
