//! Kernel virtual memory outside the physical-memory window: stacks with an unmapped guard page below them (AP stacks,
//! IST stacks) and uncached device MMIO mappings (`map_mmio`: PCIe ECAM, BARs, the xAPIC register page).
//!
//! The physical-memory window maps everything with large pages, so a 4 KiB hole for a guard page can't be punched into
//! it. `init` instead claims one empty higher-half level-4 entry of the active page table (512 GiB of virtual space)
//! and installs a level-3 table there right away, so the entry is present in every copy of the level-4 table made
//! later (the AP trampoline's transition tables share it) and later mappings inside it are visible everywhere.
//!
//! The lower half of the entry (256 GiB) holds stacks, the upper half MMIO. Stacks are handed out by a bump pointer and
//! live forever: `[guard 4 KiB, unmapped][stack, RW + NX]`, then the next stack's guard. MMIO mappings are bump
//! allocated too, each followed by an unmapped 4 KiB gap, and also live forever. Cold path (boot, core bring-up and
//! driver init only), so a spin lock serializes page-table edits.
//!
//! Why MMIO gets its own mappings: the bootloader's physical-memory window maps all of physical memory write-back with
//! 2 MiB pages and covers at least the first 4 GiB, so device memory below 4 GiB is aliased there as WB (uncached only
//! through the firmware's MTRRs), and 64-bit BARs above RAM are not in it at all. `map_mmio` maps with PCD | PWT, which
//! selects PAT entry 3; `init` checks that entry is UC (its power-up value), so the mapping is uncached whatever the
//! MTRRs say. Device memory must never be accessed through the window.

use spin::{Mutex, Once};
use x86_64::{
    PhysAddr, VirtAddr,
    registers::{control::Cr3, model_specific::Msr},
    structures::paging::{
        Mapper, OffsetPageTable, Page, PageSize, PageTable, PageTableFlags, PhysFrame, Size2MiB, Size4KiB, Translate,
        mapper::{MappedFrame, TranslateResult},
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
/// Stacks use the lower half of the claimed entry, MMIO the upper half.
const MMIO_OFFSET: u64 = L4_ENTRY_SPAN / 2;
/// Unmapped bytes after every MMIO mapping, so an access past its end faults instead of reaching the next device.
const MMIO_GAP: u64 = Size4KiB::SIZE;
/// Distinct MMIO mappings remembered for reuse (ECAM regions, BARs, the LAPIC page; QEMU uses about 10).
const MAX_MMIO_MAPPINGS: usize = 64;
/// Leaf flags of every MMIO page: PCD | PWT selects PAT entry 3 (UC, checked in `init`), PAT bit clear.
const MMIO_FLAGS: PageTableFlags = PageTableFlags::PRESENT
    .union(PageTableFlags::WRITABLE)
    .union(PageTableFlags::NO_EXECUTE)
    .union(PageTableFlags::NO_CACHE)
    .union(PageTableFlags::WRITE_THROUGH);
/// Upper bound of physical addresses: MAXPHYADDR is at most 52 on x86_64 (SDM Vol. 3A, 4.1.4; an architectural
/// bound: the CPU's own, CPUID 0x80000008, may be lower, but firmware-assigned device addresses are below it anyway).
const MAX_PHYS_ADDR: u64 = 1 << 52;
/// IA32_PAT: eight 8-bit memory types, entry `i` in bits `8i..8i+8` (SDM Vol. 3A, "Page Attribute Table"). Also read
/// by the AP trampoline setup (`cpu::smp`), which copies the BSP's value to every AP.
pub const IA32_PAT_MSR: u32 = 0x277;
/// Memory type encoding of UC in a PAT entry.
const PAT_UC: u8 = 0x00;
/// The PAT entry PCD = 1, PWT = 1, PAT = 0 selects.
const PAT_INDEX_MMIO: u8 = 3;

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

/// One `map_mmio` mapping: physical `[phys, phys + len)` at `virt` (all 4 KiB aligned).
#[derive(Clone, Copy, Debug)]
struct MmioMapping {
    phys: u64,
    len: u64,
    virt: u64,
}

struct KernelVm {
    /// Physical address of the level-4 table every core uses (one address space).
    pml4: PhysAddr,
    /// Next free stack address in the claimed level-4 entry.
    next: u64,
    end: u64,
    /// Next free MMIO address, and the end of the MMIO half.
    mmio_next: u64,
    mmio_end: u64,
    mmio: [MmioMapping; MAX_MMIO_MAPPINGS],
    mmio_count: usize,
}

static KERNEL_VM: Once<Mutex<KernelVm>> = Once::new();

/// The memory type PAT entry `index` (0..8) holds on this core.
fn pat_entry(index: u8) -> u8 {
    // SAFETY: IA32_PAT exists on every x86_64 CPU; reading it has no side effect.
    let pat = unsafe { Msr::new(IA32_PAT_MSR).read() };
    (pat >> (8 * u32::from(index))) as u8
}

/// Claims the first empty higher-half level-4 entry of the active page table for kernel stacks and MMIO. Call once,
/// on the boot CPU, after the frame allocator is up and before any other core runs (the APs copy the BSP's PAT).
///
/// Fails if PAT entry 3 is not UC (firmware reprogrammed the PAT): `map_mmio` relies on it.
pub fn init() -> Result<(), &'static str> {
    if pat_entry(PAT_INDEX_MMIO) != PAT_UC {
        return Err("PAT entry 3 is not UC: map_mmio would not be uncached");
    }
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
    KERNEL_VM.call_once(|| {
        Mutex::new(KernelVm {
            pml4,
            next: base,
            end: base + MMIO_OFFSET,
            mmio_next: base + MMIO_OFFSET,
            mmio_end: base + L4_ENTRY_SPAN,
            mmio: [MmioMapping { phys: 0, len: 0, virt: 0 }; MAX_MMIO_MAPPINGS],
            mmio_count: 0,
        })
    });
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

/// Maps the device memory `[phys, phys + len)` uncached (PCD | PWT → PAT entry 3, UC; NX; kernel only) outside the
/// physical-memory window and returns the virtual address of `phys`. Never access MMIO through the window instead.
///
/// Idempotent: a range inside one an earlier call mapped returns the existing mapping (same virtual address), so
/// callers may map the same registers again. A range that only overlaps an earlier one gets a new mapping (an alias
/// with the same memory type, which is harmless). Mappings are never removed.
///
/// Ranges of 2 MiB or more are placed so that virtual and physical addresses agree modulo 2 MiB, and every
/// 2 MiB-aligned 2 MiB chunk is mapped with one 2 MiB page (a 256 MiB ECAM region needs one page-directory page instead
/// of 128 page tables); the unaligned head and tail use 4 KiB pages.
///
/// Fails if `len` is 0, the range overflows, the MMIO virtual half (256 GiB) or the mapping table runs out, or a page
/// table can't be allocated. On a failure part-way, the virtual range stays consumed and the pages mapped so far stay
/// mapped but unrecorded (boot fails anyway).
pub fn map_mmio(phys: PhysAddr, len: u64) -> Result<VirtAddr, &'static str> {
    const SMALL: u64 = Size4KiB::SIZE;
    if len == 0 {
        return Err("map_mmio: empty range");
    }
    let start = phys.as_u64() & !(SMALL - 1);
    let end = phys
        .as_u64()
        .checked_add(len)
        .and_then(|e| e.checked_next_multiple_of(SMALL))
        .filter(|&e| e <= MAX_PHYS_ADDR)
        .ok_or("map_mmio: range beyond the physical address space")?;
    let in_page = phys.as_u64() - start;

    let mut vm = vm().lock();
    if let Some(m) = vm.mmio[..vm.mmio_count].iter().find(|m| m.phys <= start && end <= m.phys + m.len) {
        return Ok(VirtAddr::new(m.virt + (phys.as_u64() - m.phys)));
    }
    if vm.mmio_count == MAX_MMIO_MAPPINGS {
        return Err("map_mmio: too many MMIO mappings");
    }
    let size = end - start;
    let virt = mmio_placement(vm.mmio_next, start, size)
        .filter(|&v| v.checked_add(size + MMIO_GAP).is_some_and(|e| e <= vm.mmio_end))
        .ok_or("map_mmio: MMIO virtual range exhausted")?;
    // Claimed before mapping, so a half-mapped range from a failure below is never handed out again.
    vm.mmio_next = virt + size + MMIO_GAP;

    // SAFETY: the lock is held.
    let mut table = unsafe { page_table(&vm) };
    let mut frames = get_frame_allocator();
    for (offset, step) in mmio_pages(start, size) {
        let (p, v) = (start + offset, virt + offset);
        // SAFETY: `v` is in the MMIO half of the claimed level-4 entry, in the range just claimed, so nothing maps or
        // uses it yet (2 MiB steps: `v` is 2 MiB aligned since `v ≡ p (mod 2 MiB)`). `p` is device memory the caller
        // names; the mapping is UC (PAT entry 3, checked in `init`) and creates no Rust reference to it. Intermediate
        // tables come from LLFree.
        let result = unsafe {
            if step == Size2MiB::SIZE {
                table
                    .map_to(
                        Page::<Size2MiB>::from_start_address_unchecked(VirtAddr::new(v)),
                        PhysFrame::<Size2MiB>::from_start_address_unchecked(PhysAddr::new(p)),
                        MMIO_FLAGS,
                        &mut frames,
                    )
                    .map(|flush| flush.flush())
                    .map_err(|_| ())
            } else {
                table
                    .map_to(
                        Page::<Size4KiB>::from_start_address_unchecked(VirtAddr::new(v)),
                        PhysFrame::<Size4KiB>::from_start_address_unchecked(PhysAddr::new(p)),
                        MMIO_FLAGS,
                        &mut frames,
                    )
                    .map(|flush| flush.flush())
                    .map_err(|_| ())
            }
        };
        result.map_err(|_| "map_mmio: failed to map an MMIO page")?;
    }
    let count = vm.mmio_count;
    vm.mmio[count] = MmioMapping { phys: start, len: size, virt };
    vm.mmio_count += 1;
    Ok(VirtAddr::new(virt + in_page))
}

/// Where an MMIO range of `size` bytes (4 KiB multiple) starting at physical `start` (4 KiB aligned) goes, given the
/// next free virtual address `next`: `next` itself for ranges below 2 MiB, else the first address at or above it that
/// agrees with `start` modulo 2 MiB (so 2 MiB-aligned physical chunks land on 2 MiB-aligned virtual pages). `None` on
/// overflow.
fn mmio_placement(next: u64, start: u64, size: u64) -> Option<u64> {
    const HUGE: u64 = Size2MiB::SIZE;
    if size < HUGE {
        return Some(next);
    }
    next.checked_next_multiple_of(HUGE)?.checked_add(start % HUGE)
}

/// The pages that map `[start, start + size)` (both 4 KiB aligned): `(offset, page size)` in address order, a 2 MiB
/// page wherever the physical address is 2 MiB aligned and at least 2 MiB remain, else a 4 KiB page. They tile the
/// range exactly.
fn mmio_pages(start: u64, size: u64) -> impl Iterator<Item = (u64, u64)> {
    const HUGE: u64 = Size2MiB::SIZE;
    const SMALL: u64 = Size4KiB::SIZE;
    let mut offset = 0;
    core::iter::from_fn(move || {
        if offset >= size {
            return None;
        }
        let step = if (start + offset).is_multiple_of(HUGE) && size - offset >= HUGE { HUGE } else { SMALL };
        let page = (offset, step);
        offset += step;
        Some(page)
    })
}

/// The physical address, leaf flags and page size `addr` translates to in the active page table, or `None` if it is
/// unmapped.
pub fn translate_page(addr: VirtAddr) -> Option<(PhysAddr, PageTableFlags, u64)> {
    let vm = vm().lock();
    // SAFETY: the lock is held; `translate` only reads.
    let table = unsafe { page_table(&vm) };
    match table.translate(addr) {
        TranslateResult::Mapped { frame, offset, flags } => {
            let size = match frame {
                MappedFrame::Size4KiB(_) => Size4KiB::SIZE,
                MappedFrame::Size2MiB(_) => Size2MiB::SIZE,
                MappedFrame::Size1GiB(_) => 1 << 30,
            };
            Some((frame.start_address() + offset, flags, size))
        }
        TranslateResult::NotMapped | TranslateResult::InvalidFrameAddress(_) => None,
    }
}

/// The physical address and leaf flags `addr` translates to in the active page table, or `None` if it is unmapped.
#[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
pub fn translate(addr: VirtAddr) -> Option<(PhysAddr, PageTableFlags)> {
    translate_page(addr).map(|(phys, flags, _)| (phys, flags))
}

/// The memory type (PAT encoding: 0 UC, 1 WC, 4 WT, 5 WP, 6 WB, 7 UC-) the page at `addr` gets from its PAT index,
/// or `None` if unmapped. For 4 KiB pages the PAT bit is bit 7 (`HUGE_PAGE` in `PageTableFlags`); for 2 MiB pages it is
/// bit 12, which `translate` rejects as a misaligned frame (so a mapped 2 MiB page has it clear).
#[cfg(test)]
pub fn page_memory_type(addr: VirtAddr) -> Option<u8> {
    let (_, flags, size) = translate_page(addr)?;
    let pat = size == Size4KiB::SIZE && flags.contains(PageTableFlags::HUGE_PAGE);
    let index = u8::from(pat) << 2
        | u8::from(flags.contains(PageTableFlags::NO_CACHE)) << 1
        | u8::from(flags.contains(PageTableFlags::WRITE_THROUGH));
    Some(pat_entry(index))
}

/// The virtual range `map_mmio` hands out from.
#[cfg(test)]
pub fn mmio_range() -> (VirtAddr, VirtAddr) {
    let vm = vm().lock();
    (VirtAddr::new(vm.mmio_end - MMIO_OFFSET), VirtAddr::new(vm.mmio_end))
}

/// Test helper: panics unless every page of `[addr, addr + len)` is mapped present, writable, NX, kernel-only and UC
/// (by its PAT index), inside the MMIO half and not in the physical-memory window.
#[cfg(test)]
pub fn assert_uncached_mmio(addr: VirtAddr, len: u64) {
    let (lo, hi) = mmio_range();
    assert!(addr >= lo && addr + len <= hi, "{addr:?}+{len:#x} is outside the MMIO range {lo:?}..{hi:?}");
    let window = crate::memory::mapping::get_phys_offset().as_u64();
    // The window starts at `window` and covers physical memory; the claimed entry was empty when `init` ran, so the
    // window can't reach into it. Checked anyway: the address is not where the window maps its physical address.
    let mut page = addr.align_down(Size4KiB::SIZE);
    while page < addr + len {
        let (phys, flags, size) = translate_page(page).unwrap_or_else(|| panic!("MMIO page {page:?} is not mapped"));
        assert_ne!(page.as_u64(), window + phys.as_u64(), "MMIO page {page:?} is in the physical-memory window");
        // Spelled out rather than `MMIO_FLAGS`, so a change to that constant can't weaken this check.
        let required = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE
            | PageTableFlags::NO_CACHE
            | PageTableFlags::WRITE_THROUGH;
        assert!(flags.contains(required), "MMIO page {page:?}: {flags:?}");
        assert!(!flags.contains(PageTableFlags::USER_ACCESSIBLE), "MMIO page {page:?} is user accessible");
        // PAT bit clear: bit 7 of a 4 KiB entry (`HUGE_PAGE` in `PageTableFlags`). For a 2 MiB entry it is bit 12,
        // which `translate_page` reports as unmapped (misaligned frame), so a mapped 2 MiB page has it clear.
        assert!(
            size != Size4KiB::SIZE || !flags.contains(PageTableFlags::HUGE_PAGE),
            "MMIO page {page:?} has the PAT bit set: {flags:?}"
        );
        // Not in the window's level-4 entries (the window covers < 512 GiB of physical memory on our VMs, so at most
        // two).
        let window_p4 = VirtAddr::new(window).p4_index();
        let p4 = page.p4_index();
        assert!(
            p4 != window_p4 && u16::from(p4) != u16::from(window_p4) + 1,
            "MMIO page {page:?} shares a level-4 entry with the physical-memory window at {window:#x}"
        );
        assert_eq!(page_memory_type(page), Some(PAT_UC), "MMIO page {page:?} is not UC");
        // Next leaf page (a 2 MiB page is checked once).
        page = page.align_down(size) + size;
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
    use alloc::vec::Vec;
    use core::ptr::{read_volatile, write_volatile};

    use x86_64::structures::paging::{PageSize, Size4KiB};

    use x86_64::{PhysAddr, VirtAddr, structures::paging::Size2MiB};

    use super::{
        GUARD_SIZE, PAT_INDEX_MMIO, PAT_UC, alloc_stack, assert_guarded, assert_uncached_mmio, map_mmio, mmio_range,
        pat_entry, translate, translate_page, vm,
    };

    /// Physical addresses far above QEMU's RAM and PCI windows: mapped by these tests, never accessed.
    const UNUSED_PHYS: u64 = 0x7F_0000_0000;

    #[test_case]
    fn mmio_mapping_is_uncached_outside_the_window_and_idempotent() {
        let phys = PhysAddr::new(UNUSED_PHYS + 0x123);
        let v = map_mmio(phys, 0x10).expect("map_mmio failed");
        assert_eq!(v.as_u64() % Size4KiB::SIZE, 0x123, "offset inside the page is kept");
        assert_eq!(translate(v).map(|t| t.0), Some(phys));
        assert_uncached_mmio(v, 0x10);
        // The page after the mapping is the unmapped gap.
        assert_eq!(translate(v.align_down(Size4KiB::SIZE) + Size4KiB::SIZE), None);
        // Same range, and a range inside it: the existing mapping.
        assert_eq!(map_mmio(phys, 0x10), Ok(v));
        assert_eq!(map_mmio(PhysAddr::new(UNUSED_PHYS + 0xFF8), 8), Ok(v - 0x123u64 + 0xFF8u64));
        // A range reaching past it gets a mapping of its own, also uncached.
        let w = map_mmio(PhysAddr::new(UNUSED_PHYS), 0x2000).expect("map_mmio failed");
        assert_ne!(w.align_down(Size4KiB::SIZE), v.align_down(Size4KiB::SIZE));
        assert_eq!(translate(w + 0x1000u64).map(|t| t.0), Some(PhysAddr::new(UNUSED_PHYS + 0x1000)));
        assert_uncached_mmio(w, 0x2000);
        assert!(map_mmio(phys, 0).is_err());
        assert!(map_mmio(PhysAddr::new(0x1000), u64::MAX).is_err(), "overflowing range");
        assert!(map_mmio(PhysAddr::new((1 << 52) - 0x1000), 0x2000).is_err(), "beyond 52 bits");
    }

    #[test_case]
    fn large_mmio_mapping_uses_2mib_pages_in_the_aligned_middle() {
        // One 4 KiB page before a 2 MiB boundary, two 2 MiB pages, then 8 KiB.
        let phys = UNUSED_PHYS + 0x1000_0000 - 0x1000;
        let len = 0x1000 + 2 * Size2MiB::SIZE + 0x2000;
        let v = map_mmio(PhysAddr::new(phys), len).expect("map_mmio failed");
        assert_eq!(v.as_u64() % Size2MiB::SIZE, phys % Size2MiB::SIZE, "virtual and physical agree mod 2 MiB");
        let expect = [(0, Size4KiB::SIZE), (0x1000, Size2MiB::SIZE), (0x1000 + Size2MiB::SIZE, Size2MiB::SIZE)];
        for (off, size) in expect.into_iter().chain([(len - 0x2000, Size4KiB::SIZE), (len - 0x1000, Size4KiB::SIZE)]) {
            let (p, _, s) = translate_page(v + off).expect("unmapped");
            assert_eq!((p.as_u64(), s), (phys + off, size), "offset {off:#x}");
        }
        assert_eq!(translate(v + len), None, "gap after the mapping");
        assert_uncached_mmio(v, len);
        // A huge mapping is reused for any range inside it.
        assert_eq!(map_mmio(PhysAddr::new(phys + 0x30_0000), 4), Ok(v + 0x30_0000u64));
    }

    #[test_case]
    fn mmio_and_stacks_use_separate_halves() {
        let (lo, hi) = mmio_range();
        assert_eq!(hi - lo, super::MMIO_OFFSET);
        let stack = alloc_stack(Size4KiB::SIZE).expect("alloc_stack failed");
        assert!(stack.top() <= lo, "stack {stack:?} in the MMIO half");
        let m = map_mmio(PhysAddr::new(UNUSED_PHYS + 0x2000_0000), 8).expect("map_mmio failed");
        assert!(m >= lo && m < hi);
        let vm = vm().lock();
        assert_eq!(vm.end, lo.as_u64());
        assert!(VirtAddr::new(vm.mmio_next) <= hi);
    }

    /// Property test of the page split and placement over many pseudo-random `(phys, len)` (xorshift, fixed seed): the
    /// pages tile the range exactly, 2 MiB pages sit on 2 MiB-aligned physical and virtual addresses, no 2 MiB page is
    /// missed (a 4 KiB page never starts a 2 MiB-aligned chunk that fits), and placement never goes below `next`.
    #[test_case]
    fn mmio_page_split_and_placement_properties() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut huge_pages, mut cases) = (0, 0);
        for _ in 0..3000 {
            let start = (rand() % (1 << 40)) & !0xFFF;
            // Mostly small and around 2 MiB multiples, sometimes up to 64 MiB.
            let size = match rand() % 3 {
                0 => (rand() % 64 + 1) << 12,
                1 => ((rand() % 4) << 21) + ((rand() % 1024) << 12) + 0x1000,
                _ => ((rand() % (16 << 10)) + 1) << 12,
            };
            let next = (rand() % (1 << 38)) & !0xFFF;
            let virt = super::mmio_placement(next, start, size).expect("placement overflowed");
            assert!(virt >= next, "placement {virt:#x} below next {next:#x}");
            if size >= Size2MiB::SIZE {
                assert_eq!(virt % Size2MiB::SIZE, start % Size2MiB::SIZE);
                assert!(virt - next < 2 * Size2MiB::SIZE);
            } else {
                assert_eq!(virt, next);
            }
            let mut expect = 0;
            for (offset, step) in super::mmio_pages(start, size) {
                assert_eq!(offset, expect, "gap or overlap at {offset:#x} (start {start:#x} size {size:#x})");
                let p = start + offset;
                if step == Size2MiB::SIZE {
                    assert!(p.is_multiple_of(Size2MiB::SIZE) && (virt + offset).is_multiple_of(Size2MiB::SIZE));
                    huge_pages += 1;
                } else {
                    assert_eq!(step, Size4KiB::SIZE);
                    assert!(
                        !(p.is_multiple_of(Size2MiB::SIZE) && size - offset >= Size2MiB::SIZE),
                        "missed a 2 MiB page"
                    );
                }
                expect += step;
            }
            assert_eq!(expect, size, "pages do not end at the range end");
            cases += 1;
        }
        assert!(cases == 3000 && huge_pages > 100, "vacuous: {huge_pages} 2 MiB pages");
    }

    /// `map_mmio` relies on PAT entry 3 being UC on every core (the APs copy the BSP's PAT).
    #[test_case]
    fn pat_entry_3_is_uncached_on_every_core() {
        fn entry(_: usize) -> u64 {
            u64::from(pat_entry(PAT_INDEX_MMIO))
        }
        let mut cores = 0;
        crate::cpu::smp::call::run_on_all(entry, 0, |cpu, ty| {
            assert_eq!(ty, u64::from(PAT_UC), "CPU {cpu}: PAT entry 3 is type {ty}");
            cores += 1;
        })
        .expect("run_on_all failed");
        assert!(cores >= 2, "no APs: the test is vacuous");
    }

    /// What `map_mmio` promises for `[phys, phys + len)`, checked page by page against the page tables: virtual
    /// `virt` maps physical `phys`; every 4 KiB page of the covering page range is mapped to the matching frame; a
    /// 4 KiB page lies in a 2 MiB leaf exactly when its 2 MiB-aligned chunk lies inside the covering range (only
    /// possible for ranges ≥ 2 MiB, which keep virtual ≡ physical mod 2 MiB); the page after the range is unmapped;
    /// all UC + NX.
    /// Returns the covering virtual range `[start, end)`.
    fn check_mmio_split(phys: u64, len: u64, virt: VirtAddr) -> (u64, u64) {
        const HUGE: u64 = Size2MiB::SIZE;
        const SMALL: u64 = Size4KiB::SIZE;
        let start = phys & !(SMALL - 1);
        let end = (phys + len).next_multiple_of(SMALL);
        let vstart = virt.as_u64() - (phys - start);
        assert_eq!(virt.as_u64() % SMALL, phys % SMALL, "{phys:#x}+{len:#x}: offset in the page lost");
        if end - start >= HUGE {
            assert_eq!(vstart % HUGE, start % HUGE, "{phys:#x}+{len:#x}: virtual and physical differ mod 2 MiB");
        }
        let (mut huge_pages, mut small_pages) = (0, 0);
        let mut off = 0;
        while start + off < end {
            let p = start + off;
            let chunk = p & !(HUGE - 1);
            let expect_huge = chunk >= start && chunk + HUGE <= end;
            let (got, _, size) = translate_page(VirtAddr::new(vstart + off))
                .unwrap_or_else(|| panic!("{phys:#x}+{len:#x}: page at offset {off:#x} unmapped"));
            assert_eq!(got.as_u64(), p, "{phys:#x}+{len:#x}: offset {off:#x} maps the wrong frame");
            assert_eq!(size, if expect_huge { HUGE } else { SMALL }, "{phys:#x}+{len:#x}: offset {off:#x} page size");
            if size == HUGE && p == chunk {
                huge_pages += 1;
            } else if size == SMALL {
                small_pages += 1;
            }
            off += SMALL;
        }
        assert_eq!(huge_pages * HUGE + small_pages * SMALL, end - start, "{phys:#x}+{len:#x}: pages do not tile");
        assert_eq!(translate(VirtAddr::new(vstart + (end - start))), None, "{phys:#x}+{len:#x}: no gap after");
        assert_uncached_mmio(virt, len);
        (vstart, vstart + (end - start))
    }

    /// Model check of the 2 MiB / 4 KiB split over the boundary cases. Uses 9 of the 64 mapping slots (shared by the
    /// whole test binary: ECAM, the LAPIC page, BARs and the other tests use about 10).
    #[test_case]
    fn mmio_split_matches_the_model_at_the_boundaries() {
        const HUGE: u64 = Size2MiB::SIZE;
        const SMALL: u64 = Size4KiB::SIZE;
        // 32 MiB apart, 2 MiB aligned, above the ranges the other tests use.
        let base = |i: u64| UNUSED_PHYS + 0x4000_0000 + i * 0x200_0000;
        let cases = [
            (base(0), HUGE),                             // exactly one 2 MiB page
            (base(1), HUGE - 1),                         // rounds up to one 2 MiB page
            (base(2), HUGE - SMALL),                     // one page short: 511 small pages
            (base(3) + SMALL, HUGE),                     // 2 MiB long but no aligned chunk inside: all small
            (base(4) - 0x800, HUGE + SMALL),             // small head, one 2 MiB page, small tail; offset 0x800
            (base(5) + 0xFFF, 2),                        // two small pages, offset 0xFFF
            (base(6), 2 * HUGE + SMALL),                 // two 2 MiB pages, small tail
            (base(7) - 3 * SMALL, 3 * HUGE + 5 * SMALL), // small head, three 2 MiB pages, small tail
            (base(8) + HUGE - SMALL, HUGE + 2 * SMALL),  // head, one 2 MiB page, tail; aligned start 1 page short
        ];
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (phys, len) in cases {
            let virt = map_mmio(PhysAddr::new(phys), len).expect("map_mmio failed");
            let (s, e) = check_mmio_split(phys, len, virt);
            for &(s2, e2) in &ranges {
                // Disjoint, and at least the 4 KiB gap between any two.
                assert!(e + GUARD_SIZE <= s2 || e2 + GUARD_SIZE <= s, "{s:#x}..{e:#x} too close to {s2:#x}..{e2:#x}");
            }
            ranges.push((s, e));
            // The same range again: the same mapping.
            assert_eq!(map_mmio(PhysAddr::new(phys), len), Ok(virt), "{phys:#x}+{len:#x} not idempotent");
        }
        // Huge pages did occur (the model is not vacuous).
        assert!(ranges.iter().any(|&(s, _)| translate_page(VirtAddr::new(s)).is_some_and(|t| t.2 == HUGE)));
    }

    /// A range starting before an earlier mapping and ending inside it is not "inside" it: it gets a new mapping, and
    /// both translate to the right frames.
    #[test_case]
    fn mmio_range_overlapping_the_start_of_an_earlier_one_is_mapped_anew() {
        let phys = UNUSED_PHYS + 0x3000_0000;
        let a = map_mmio(PhysAddr::new(phys + 0x1000), 0x2000).expect("map_mmio failed");
        let b = map_mmio(PhysAddr::new(phys), 0x2000).expect("map_mmio failed");
        assert_ne!(b + 0x1000u64, a, "the overlapping range reused the earlier mapping");
        assert_eq!(translate(b + 0x1000u64).map(|t| t.0), Some(PhysAddr::new(phys + 0x1000)));
        assert_eq!(translate(a).map(|t| t.0), Some(PhysAddr::new(phys + 0x1000)));
        assert_uncached_mmio(a, 0x2000);
        assert_uncached_mmio(b, 0x2000);
        // The last byte of the earlier range, alone: inside it, so served by it.
        assert_eq!(map_mmio(PhysAddr::new(phys + 0x2FFF), 1), Ok(a + 0x1FFFu64));
        // One byte past its end: not inside.
        assert_ne!(map_mmio(PhysAddr::new(phys + 0x2FFF), 2), Ok(a + 0x1FFFu64));
    }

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
