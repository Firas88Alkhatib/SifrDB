//! Kernel virtual memory outside the physical-memory window: today only stacks with an unmapped guard page below them
//! (AP stacks, IST stacks).
//!
//! The physical-memory window maps everything with large pages, so a 4 KiB hole for a guard page can't be punched into
//! it. `init` instead claims one empty higher-half level-4 entry of the active page table (512 GiB of virtual space)
//! and installs a level-3 table there right away, so the entry is present in every copy of the level-4 table made
//! later (the AP trampoline's transition tables share it) and later mappings inside it are visible everywhere.
//!
//! Stacks are handed out by a bump pointer and live forever: `[guard 4 KiB, unmapped][stack, RW + NX]`, then the next
//! stack's guard. Cold path (boot and core bring-up only), so a spin lock serializes page-table edits.

use spin::{Mutex, Once};
use x86_64::{
    PhysAddr, VirtAddr,
    registers::control::Cr3,
    structures::paging::{
        Mapper, OffsetPageTable, Page, PageSize, PageTable, PageTableFlags, PhysFrame, Size4KiB, Translate,
        mapper::TranslateResult,
    },
};

use crate::memory::{
    frame_allocator::get_frame_allocator,
    mapping::{get_phys_offset, phys_to_virt_mut},
};

/// Size of the unmapped page below every stack.
pub const GUARD_SIZE: u64 = Size4KiB::SIZE;
/// Bytes of virtual space one level-4 entry covers.
const L4_ENTRY_SPAN: u64 = 1 << 39;

/// A stack mapped at `[bottom, top)`, with the unmapped guard page `[guard, bottom)` right below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardedStack {
    guard: VirtAddr,
    bottom: VirtAddr,
    top: VirtAddr,
}

impl GuardedStack {
    /// The stack of `size` bytes (a multiple of 4 KiB) that ends at `top`, as `alloc_stack` lays it out. For stacks
    /// whose top is stored elsewhere (the TSS); it does not check that the memory is a stack.
    pub fn from_top(top: VirtAddr, size: u64) -> GuardedStack {
        let bottom = top - size;
        GuardedStack { guard: bottom - GUARD_SIZE, bottom, top }
    }

    /// Start of the guard page (unmapped; a push past `bottom` faults here).
    pub fn guard(&self) -> VirtAddr {
        self.guard
    }

    /// Lowest mapped byte.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub fn bottom(&self) -> VirtAddr {
        self.bottom
    }

    /// One past the highest mapped byte: the initial stack pointer (page-aligned, so 16-byte aligned).
    pub fn top(&self) -> VirtAddr {
        self.top
    }
}

struct KernelVm {
    /// Physical address of the level-4 table every core uses (one address space).
    pml4: PhysAddr,
    /// Next free virtual address in the claimed level-4 entry.
    next: u64,
    end: u64,
}

static KERNEL_VM: Once<Mutex<KernelVm>> = Once::new();

/// Claims the first empty higher-half level-4 entry of the active page table for kernel stacks. Call once, on the
/// boot CPU, after the frame allocator is up and before any other core runs.
pub fn init() -> Result<(), &'static str> {
    let (l4_frame, _) = Cr3::read();
    let pml4 = l4_frame.start_address();
    // SAFETY: CR3 holds the physical address of the active level-4 table, mapped through the physical-memory window.
    // Only the boot CPU runs, and nothing else edits page tables during `init`.
    let table = unsafe { &mut *phys_to_virt_mut::<PageTable>(pml4) };
    let slot = (256..512).find(|&i| table[i].is_unused()).ok_or("no free higher-half level-4 entry for stacks")?;

    let l3: PhysFrame<Size4KiB> = get_frame_allocator().allocate().ok_or("out of frames for the stack page table")?;
    // SAFETY: the frame was just allocated (nobody else uses it) and is mapped through the physical-memory window.
    unsafe { phys_to_virt_mut::<PageTable>(l3.start_address()).write(PageTable::new()) };
    // No NO_EXECUTE here: the leaf entries decide. Present before any copy of the level-4 table is made.
    table[slot].set_frame(l3, PageTableFlags::PRESENT | PageTableFlags::WRITABLE);

    // Sign-extend: entries 256..512 are the upper canonical half.
    let base = VirtAddr::new_truncate(slot as u64 * L4_ENTRY_SPAN).as_u64();
    KERNEL_VM.call_once(|| Mutex::new(KernelVm { pml4, next: base, end: base + L4_ENTRY_SPAN }));
    Ok(())
}

fn vm() -> &'static Mutex<KernelVm> {
    KERNEL_VM.get().expect("memory::vmm not initialized")
}

/// The active level-4 table as an `OffsetPageTable`.
///
/// # Safety
///
/// The caller holds the `KERNEL_VM` lock (the only code that edits page tables after boot), so no other `&mut` to the
/// table exists while the returned value lives.
unsafe fn page_table(vm: &KernelVm) -> OffsetPageTable<'static> {
    // SAFETY: `vm.pml4` is the level-4 table every core uses, mapped through the physical-memory window at the offset
    // passed below; the caller holds the lock.
    unsafe {
        OffsetPageTable::new(&mut *phys_to_virt_mut::<PageTable>(vm.pml4), VirtAddr::new(get_phys_offset().as_u64()))
    }
}

/// Maps a new stack of `size` bytes (rounded up to 4 KiB) with an unmapped guard page below it: present, writable,
/// no-execute, kernel only. Stacks are never freed. Fails if the virtual range or physical memory runs out. On a
/// failure part-way, the virtual range is still consumed (never handed out again), the frame that could not be mapped
/// goes back to LLFree, and the pages mapped before it stay mapped but unused (boot fails anyway).
pub fn alloc_stack(size: u64) -> Result<GuardedStack, &'static str> {
    let size = size.checked_next_multiple_of(Size4KiB::SIZE).filter(|&s| s != 0).ok_or("bad stack size")?;
    let mut vm = vm().lock();
    let guard = vm.next;
    let bottom = guard + GUARD_SIZE;
    let top = bottom.checked_add(size).filter(|&t| t <= vm.end).ok_or("kernel stack virtual range exhausted")?;
    // Claimed before mapping, so a half-mapped range from a failure below is never mapped again.
    vm.next = top;

    // SAFETY: the lock is held.
    let mut table = unsafe { page_table(&vm) };
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    let mut frames = get_frame_allocator();
    let first = Page::<Size4KiB>::containing_address(VirtAddr::new(bottom));
    let last = Page::<Size4KiB>::containing_address(VirtAddr::new(top - 1));
    for page in Page::range_inclusive(first, last) {
        let frame = frames.allocate::<Size4KiB>().ok_or("out of frames for a stack")?;
        // SAFETY: `page` is in the claimed level-4 entry, in the range just claimed, so nothing maps or uses it yet;
        // `frame` is fresh from LLFree. Intermediate tables come from LLFree too. NX needs EFER.NXE, which the
        // bootloader sets.
        match unsafe { table.map_to(page, frame, flags, &mut frames) } {
            Ok(flush) => flush.flush(),
            Err(_) => {
                // SAFETY: `frame` came from `allocate` above and was not mapped, so nothing uses it.
                unsafe { frames.deallocate(frame) };
                return Err("failed to map a stack page");
            }
        }
    }
    Ok(GuardedStack { guard: VirtAddr::new(guard), bottom: VirtAddr::new(bottom), top: VirtAddr::new(top) })
}

/// The physical address and leaf flags `addr` translates to in the active page table, or `None` if it is unmapped.
#[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
pub fn translate(addr: VirtAddr) -> Option<(PhysAddr, PageTableFlags)> {
    let vm = vm().lock();
    // SAFETY: the lock is held; `translate` only reads.
    let table = unsafe { page_table(&vm) };
    match table.translate(addr) {
        TranslateResult::Mapped { frame, offset, flags } => Some((frame.start_address() + offset, flags)),
        TranslateResult::NotMapped | TranslateResult::InvalidFrameAddress(_) => None,
    }
}

/// Test helper: panics unless `stack`'s guard page is unmapped and every stack page is mapped writable and NX.
#[cfg(test)]
pub fn assert_guarded(stack: &GuardedStack) {
    assert!(stack.guard().is_aligned(GUARD_SIZE) && stack.bottom() == stack.guard() + GUARD_SIZE);
    assert!(stack.top() > stack.bottom() && stack.top().is_aligned(Size4KiB::SIZE));
    for addr in [stack.guard(), stack.guard() + (GUARD_SIZE - 8)] {
        assert_eq!(translate(addr), None, "guard page byte {addr:?} is mapped");
    }
    let mut page = stack.bottom();
    while page < stack.top() {
        let (_, flags) = translate(page).unwrap_or_else(|| panic!("stack page {page:?} is not mapped"));
        assert!(flags.contains(PageTableFlags::PRESENT | PageTableFlags::WRITABLE), "stack page {page:?}: {flags:?}");
        assert!(flags.contains(PageTableFlags::NO_EXECUTE), "stack page {page:?} is executable");
        assert!(!flags.contains(PageTableFlags::USER_ACCESSIBLE), "stack page {page:?} is user accessible");
        page += Size4KiB::SIZE;
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::{read_volatile, write_volatile};

    use x86_64::structures::paging::{PageSize, Size4KiB};

    use super::{GUARD_SIZE, alloc_stack, assert_guarded, vm};

    #[test_case]
    fn stack_is_mapped_with_a_guard_below() {
        let stack = alloc_stack(3 * Size4KiB::SIZE).expect("alloc_stack failed");
        assert_eq!(stack.top() - stack.bottom(), 3 * Size4KiB::SIZE);
        assert_guarded(&stack);
        // Every byte is usable memory backed by distinct frames.
        let words = ((stack.top() - stack.bottom()) / 8) as usize;
        let base = stack.bottom().as_mut_ptr::<u64>();
        // SAFETY: `[bottom, top)` is mapped writable (checked above) and owned by this test (stacks are never reused).
        unsafe {
            for i in 0..words {
                write_volatile(base.add(i), !(i as u64));
            }
            for i in 0..words {
                assert_eq!(read_volatile(base.add(i)), !(i as u64));
            }
        }
    }

    #[test_case]
    fn sizes_round_up_to_pages() {
        let stack = alloc_stack(100).expect("alloc_stack failed");
        assert_eq!(stack.top() - stack.bottom(), Size4KiB::SIZE);
        assert_guarded(&stack);
        assert!(alloc_stack(0).is_err());
    }

    #[test_case]
    fn consecutive_stacks_do_not_overlap_and_each_has_its_own_guard() {
        let a = alloc_stack(2 * Size4KiB::SIZE).expect("alloc_stack failed");
        let b = alloc_stack(2 * Size4KiB::SIZE).expect("alloc_stack failed");
        // `b` starts above `a`: its guard is right at `a`'s top, so an overflow of `b` can't reach `a`.
        assert!(b.guard() >= a.top(), "{a:?} and {b:?} overlap");
        assert_eq!(b.bottom(), b.guard() + GUARD_SIZE);
        assert_guarded(&a);
        assert_guarded(&b);
        let vm = vm().lock();
        assert!(b.top().as_u64() <= vm.next && vm.next <= vm.end);
        // Higher half (upper canonical).
        assert!(a.guard().as_u64() >= 0xFFFF_8000_0000_0000);
    }
}
