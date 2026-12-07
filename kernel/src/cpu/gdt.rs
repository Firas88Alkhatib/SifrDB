use alloc::boxed::Box;
use core::mem::MaybeUninit;
use x86_64::{
    VirtAddr,
    instructions::tables::load_tss,
    registers::segmentation::{self, Segment},
    structures::{
        gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector},
        tss::TaskStateSegment,
    },
};

/// Interrupt Stack Table slots in the TSS. The IDT entries must use the same index (`set_stack_index`).
pub mod ist {
    pub const NMI: u16 = 0;
    pub const DOUBLE_FAULT: u16 = 1;
    pub const MACHINE_CHECK: u16 = 2;
}

const STACK_SIZE: usize = 16 * 1024;

/// 16-byte alignment, as the System V ABI expects for the stack pointer.
#[repr(C, align(16))]
struct Stack([u8; STACK_SIZE]);

/// Allocates a stack that lives forever and returns its top (stacks grow down).
fn alloc_stack() -> VirtAddr {
    // `new_uninit` avoids building the 16 KiB array on the current stack first.
    let stack: &'static mut MaybeUninit<Stack> = Box::leak(Box::new_uninit());
    VirtAddr::from_ptr(stack.as_ptr()) + STACK_SIZE as u64
}

#[derive(Debug)]
pub struct SegmentSelectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_code: SegmentSelector,
    pub user_data: SegmentSelector,
    pub tss_sel: SegmentSelector,
}

#[repr(align(4096))]
#[derive(Debug)]
pub struct GDT {
    table: GlobalDescriptorTable,
    tss: TaskStateSegment,
    selectors: SegmentSelectors,
}

impl GDT {
    pub fn new() -> &'static Self {
        // Move to the heap first: the TSS descriptor stores the TSS's address, so the TSS must already be at
        // its final location when the descriptor is created.
        let gdt = Box::leak(Box::new(Self {
            table: GlobalDescriptorTable::new(),
            tss: TaskStateSegment::new(),
            selectors: SegmentSelectors {
                kernel_code: SegmentSelector::NULL,
                kernel_data: SegmentSelector::NULL,
                user_code: SegmentSelector::NULL,
                user_data: SegmentSelector::NULL,
                tss_sel: SegmentSelector::NULL,
            },
        }));

        // Dedicated stacks for exceptions that can arrive while the current stack is unusable.
        gdt.tss.interrupt_stack_table[ist::NMI as usize] = alloc_stack();
        gdt.tss.interrupt_stack_table[ist::DOUBLE_FAULT as usize] = alloc_stack();
        gdt.tss.interrupt_stack_table[ist::MACHINE_CHECK as usize] = alloc_stack();

        let kernel_code = gdt.table.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.table.append(Descriptor::kernel_data_segment());
        let user_code = gdt.table.append(Descriptor::user_code_segment());
        let user_data = gdt.table.append(Descriptor::user_data_segment());
        // SAFETY: `gdt` is leaked, so the TSS stays valid at this address forever and is never moved.
        let tss_sel = gdt.table.append(unsafe { Descriptor::tss_segment_unchecked(&raw const gdt.tss) });
        gdt.selectors = SegmentSelectors { kernel_code, kernel_data, user_code, user_data, tss_sel };

        gdt
    }
    pub fn load(&'static self) {
        self.table.load();
        unsafe {
            segmentation::CS::set_reg(self.selectors.kernel_code);
            segmentation::SS::set_reg(self.selectors.kernel_data);
            segmentation::DS::set_reg(self.selectors.kernel_data);
            segmentation::ES::set_reg(self.selectors.kernel_data);
            // segmentation::FS::set_reg(self.selectors.kernel_data);
            // segmentation::GS::set_reg(self.selectors.kernel_data);
            load_tss(self.selectors.tss_sel);
        }
    }
}
