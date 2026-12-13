//! [`DmaRegion`]: one physically contiguous, zeroed, owning block for rings and queues (cold path).

use core::ptr::NonNull;

use x86_64::{
    PhysAddr, VirtAddr,
    structures::paging::{PageSize, Size2MiB, Size4KiB},
};

use super::DmaError;
use crate::memory::{frame_allocator::get_frame_allocator, mapping::phys_to_virt_mut};

/// Plain data a device may read or write: any bit pattern is a valid value, there are no padding bytes (a view's
/// bytes are all initialized), no pointers, references or interior mutability.
///
/// # Safety
///
/// Implement only for types that meet every rule above (`#[repr(C)]` structs of integers whose fields leave no gaps,
/// integer arrays).
pub unsafe trait DmaPod: Copy + 'static {}

macro_rules! dma_pod {
    ($($t:ty),*) => {
        $(
            // SAFETY: an integer: every bit pattern is valid, no padding, no pointers.
            unsafe impl DmaPod for $t {}
        )*
    };
}
dma_pod!(u8, u16, u32, u64, u128, i8, i16, i32, i64, i128);
// SAFETY: an array of plain data has no padding between elements and every bit pattern of each is valid.
unsafe impl<T: DmaPod, const N: usize> DmaPod for [T; N] {}

/// Alignment of a [`DmaRegion`]'s physical (and virtual) start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionAlign {
    /// 4 KiB (NVMe queues and PRP lists, virtio rings).
    Page,
    /// 2 MiB (a region a device should see as one huge page).
    Huge,
}

impl RegionAlign {
    /// Bytes of the alignment.
    pub const fn bytes(self) -> usize {
        match self {
            RegionAlign::Page => Size4KiB::SIZE as usize,
            RegionAlign::Huge => Size2MiB::SIZE as usize,
        }
    }
}

/// A physically contiguous DMA block from LLFree: `len()` bytes (the requested size rounded up to 4 KiB) starting at
/// `phys()`, aligned as asked, zeroed when created, returned to LLFree on drop. Not `Clone`.
///
/// The block is a power-of-two number of 4 KiB frames (LLFree orders), so up to half of it past `len()` is unused
/// (e.g. 12 KiB takes 16 KiB). For rings and queues allocated at driver init, not for per-packet buffers ([`alloc`]).
///
/// `&mut` views ([`as_bytes_mut`](Self::as_bytes_mut), [`view_mut`](Self::view_mut)) are for phases where the device
/// does not write the region (setup, filling a descriptor before handing it over). Memory the device writes while the
/// CPU looks (completion queues, used rings) must be read through [`ptr_at`](Self::ptr_at) with volatile reads.
///
/// [`alloc`]: super::alloc
pub struct DmaRegion {
    virt: NonNull<u8>,
    phys: PhysAddr,
    len: usize,
    /// LLFree order of the block.
    order: usize,
}

// SAFETY: the region owns its block exclusively (nothing else maps or frees it); moving the handle to another core
// moves that ownership, and `&DmaRegion` only gives shared (`&`) views.
unsafe impl Send for DmaRegion {}
// SAFETY: as above; shared views are read-only.
unsafe impl Sync for DmaRegion {}

/// LLFree order for a region of `len` bytes (rounded to 4 KiB) aligned to `align`, or `None` if `len` is 0.
pub(super) fn region_order(len: usize, align: RegionAlign) -> Option<usize> {
    if len == 0 {
        return None;
    }
    // At most 2^52 frames, so the power of two never overflows.
    let frames = len.div_ceil(Size4KiB::SIZE as usize);
    let order = frames.next_power_of_two().trailing_zeros() as usize;
    // LLFree aligns an order-n block to 2^n frames (and its base is 2 MiB aligned), so order 9 gives 2 MiB alignment.
    let align_order = (align.bytes() / Size4KiB::SIZE as usize).trailing_zeros() as usize;
    Some(order.max(align_order))
}

impl DmaRegion {
    /// A zeroed region of at least `len` bytes (rounded up to 4 KiB), aligned to `align`, from this core's LLFree
    /// reservation.
    pub fn new(len: usize, align: RegionAlign) -> Result<DmaRegion, DmaError> {
        let order = region_order(len, align).ok_or(DmaError::ZeroLength)?;
        if order > llfree::TREE_ORDER {
            return Err(DmaError::TooLarge);
        }
        let len = len.div_ceil(Size4KiB::SIZE as usize) * Size4KiB::SIZE as usize;
        let phys = get_frame_allocator().allocate_order(order).ok_or(DmaError::OutOfMemory)?;
        debug_assert!(phys.is_aligned(align.bytes() as u64), "LLFree block {phys:?} of order {order} misaligned");
        let virt = phys_to_virt_mut::<u8>(phys);
        // SAFETY: the block is ours (just allocated from LLFree), mapped writable through the physical-memory window,
        // and at least `len` bytes long (`region_order` rounded up).
        unsafe { core::ptr::write_bytes(virt, 0, len) };
        let virt = NonNull::new(virt).ok_or(DmaError::OutOfMemory)?;
        Ok(DmaRegion { virt, phys, len, order })
    }

    /// Physical address of the first byte (what the device is given). A device may write the region only while the
    /// CPU uses nothing but [`ptr_at`](Self::ptr_at) with volatile access on it (no `as_bytes`/`view` borrow held);
    /// otherwise give it only to a device that reads (module docs of `dma`).
    #[inline]
    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    /// Virtual address of the first byte (in the physical-memory window).
    #[inline]
    pub fn virt(&self) -> VirtAddr {
        VirtAddr::from_ptr(self.virt.as_ptr())
    }

    /// Bytes (the requested size rounded up to 4 KiB).
    #[inline]
    #[allow(clippy::len_without_is_empty, reason = "a region is never empty")]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Physical address of byte `offset`, or `None` past the end.
    #[inline]
    pub fn phys_at(&self, offset: usize) -> Option<PhysAddr> {
        (offset < self.len).then(|| self.phys + offset as u64)
    }

    /// The whole region as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `len` bytes from `virt` are this region's (mapped, initialized: zeroed at creation), alive while
        // `self` is borrowed.
        unsafe { core::slice::from_raw_parts(self.virt.as_ptr(), self.len) }
    }

    /// The whole region as mutable bytes.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `as_bytes`; `&mut self` makes this the only view.
        unsafe { core::slice::from_raw_parts_mut(self.virt.as_ptr(), self.len) }
    }

    /// Checks that `count` `T`s fit at `offset` and that `offset` is aligned for `T`; returns the pointer.
    fn checked_ptr<T: DmaPod>(&self, offset: usize, count: usize) -> Option<*mut T> {
        let bytes = count.checked_mul(size_of::<T>())?;
        if offset.checked_add(bytes)? > self.len || !offset.is_multiple_of(align_of::<T>()) {
            return None;
        }
        // The base is page aligned, so an aligned offset gives an aligned pointer.
        // SAFETY: `offset + bytes <= len`, inside the region's block.
        Some(unsafe { self.virt.as_ptr().add(offset) }.cast::<T>())
    }

    /// `count` `T`s at byte `offset`, or `None` if they don't fit or `offset` is misaligned for `T`.
    pub fn view<T: DmaPod>(&self, offset: usize, count: usize) -> Option<&[T]> {
        let ptr = self.checked_ptr::<T>(offset, count)?;
        // SAFETY: in bounds and aligned (`checked_ptr`); initialized and valid for any `T: DmaPod`; borrowed from
        // `self`.
        Some(unsafe { core::slice::from_raw_parts(ptr, count) })
    }

    /// `count` mutable `T`s at byte `offset`, or `None` if they don't fit or `offset` is misaligned for `T`.
    pub fn view_mut<T: DmaPod>(&mut self, offset: usize, count: usize) -> Option<&mut [T]> {
        let ptr = self.checked_ptr::<T>(offset, count)?;
        // SAFETY: as `view`; `&mut self` makes this the only view.
        Some(unsafe { core::slice::from_raw_parts_mut(ptr, count) })
    }

    /// A raw pointer to the `T` at byte `offset` (for volatile access to memory the device writes), or `None` if it
    /// doesn't fit or is misaligned. Valid while the region lives.
    pub fn ptr_at<T: DmaPod>(&self, offset: usize) -> Option<*mut T> {
        self.checked_ptr::<T>(offset, 1)
    }

    /// Gives up the region without freeing it (a device may still write it, e.g. after a timeout): the block stays
    /// allocated forever. Returns its physical address and length.
    pub fn leak(self) -> (PhysAddr, usize) {
        let me = core::mem::ManuallyDrop::new(self);
        (me.phys, me.len)
    }
}

impl Drop for DmaRegion {
    fn drop(&mut self) {
        // SAFETY: `phys` came from `allocate_order(order)` in `new` and is freed only here, once; the contract (module
        // docs) is that the device no longer uses it, and the CPU's views borrowed `self`, so none is left.
        unsafe { get_frame_allocator().deallocate_order(self.phys, self.order) };
    }
}

impl core::fmt::Debug for DmaRegion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DmaRegion")
            .field("phys", &self.phys)
            .field("len", &self.len)
            .field("order", &self.order)
            .finish()
    }
}
