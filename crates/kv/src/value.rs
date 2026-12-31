//! [`Value`]: a string value in one heap allocation (a small header, then the bytes), reference counted by its owner
//! core only, so it can be lent zero-copy ([`Loan`]) to code that reads it while the owner keeps serving.
//!
//! A value is mutated (APPEND, INCR) in place only while nobody borrows it; a lent value is copied first
//! (copy-on-write). The count is a plain integer: only the owner core touches it (taking and releasing loans happens
//! there), so `Value` and `Loan` are neither `Send` nor `Sync`; the kernel moves a loan's raw parts between cores
//! ([`Loan::into_raw`], [`Loan::from_raw`]) and releases it back on the owner.
//!
//! The header also holds the value's expiry (ADR 0013; 0: none), so a key without one costs no memory and one compare.
//! It belongs to the key, not to the bytes: every copy made to change the same key's value carries it over, and
//! [`Value::set_expiry`] changes it in place also while the value is lent (a loan's reader never looks at it).
//!
//! Length, capacity and count are `u32`: a value of more than [`MAX_CAP`] bytes is an [`AllocError`].

use alloc::alloc::{Layout, alloc, dealloc};
use core::{marker::PhantomData, ptr::NonNull, slice};

/// A failed allocation (the heap is full, or a size overflows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocError;

/// A read needs the expiry and the length: they share the first 16 bytes, which no cache line boundary splits (the
/// heaps align every block to 16).
#[repr(C)]
struct Header {
    /// Milliseconds since the Unix epoch; 0: none.
    expiry: u64,
    len: u32,
    /// The value itself plus each loan.
    refs: u32,
    cap: u32,
}

/// Bytes of a value's header.
pub const HEADER: usize = size_of::<Header>();
pub(crate) const ALIGN: usize = align_of::<Header>();
// The expiry took no room: a bigger header costs every key's memory.
const _: () = assert!(HEADER == 24);
const _: () = assert!(core::mem::offset_of!(Header, expiry) == 0 && core::mem::offset_of!(Header, len) == 8);

/// The largest capacity of a value.
pub const MAX_CAP: usize = u32::MAX as usize;

/// Smallest capacity allocated, and the growth rule's floor.
const MIN_CAP: usize = 8;

/// Whether `expiry` (0: none) has passed at `now`: the one place that says so (ADR 0013). Public for the kernel,
/// which judges a table value's expiry before it copies the value.
#[inline]
pub const fn expired(expiry: u64, now: u64) -> bool {
    expiry != 0 && now >= expiry
}

/// `cap` as a header holds it, and the allocation's layout.
fn layout(cap: usize) -> Result<(u32, Layout), AllocError> {
    let cap32 = u32::try_from(cap).map_err(|_| AllocError)?;
    let size = HEADER.checked_add(cap).ok_or(AllocError)?;
    Ok((cap32, Layout::from_size_align(size, ALIGN).map_err(|_| AllocError)?))
}

/// The capacity for `need` bytes, more than the `cap` there is: at least doubled (amortized appends), at most
/// [`MAX_CAP`].
pub(crate) fn grown(need: usize, cap: usize) -> Result<usize, AllocError> {
    if need > MAX_CAP {
        return Err(AllocError);
    }
    Ok(need.max(cap.saturating_mul(2).min(MAX_CAP)).max(MIN_CAP))
}

/// More loans of one value than its count holds: only leaked ones get there, and wrapping would free lent bytes.
#[cold]
#[inline(never)]
fn too_many_loans() -> ! {
    panic!("kv: a value was lent 2^32 times")
}

/// An owned, reference-counted byte string (module docs).
pub struct Value {
    ptr: NonNull<Header>,
    /// Not `Send`/`Sync` (also implied by `NonNull`): the count is not atomic.
    _owner: PhantomData<*mut Header>,
}

impl Value {
    /// A value holding a copy of `data`, with exactly its length as capacity (at least `MIN_CAP`) and no expiry.
    pub fn try_from_slice(data: &[u8]) -> Result<Value, AllocError> {
        let mut v = Value::with_capacity(data.len().max(MIN_CAP))?;
        // SAFETY: the capacity holds `data.len()` bytes; a fresh allocation does not overlap `data`.
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), v.data_mut(), data.len());
            v.set_len(data.len());
        }
        Ok(v)
    }

    /// An empty value with room for `cap` bytes and no expiry.
    pub(crate) fn with_capacity(cap: usize) -> Result<Value, AllocError> {
        let (cap, layout) = layout(cap)?;
        // SAFETY: `layout` has a nonzero size (the header).
        let p = unsafe { alloc(layout) }.cast::<Header>();
        let ptr = NonNull::new(p).ok_or(AllocError)?;
        // SAFETY: a fresh allocation, aligned for `Header`, large enough for it.
        unsafe { ptr.as_ptr().write(Header { expiry: 0, len: 0, refs: 1, cap }) };
        Ok(Value { ptr, _owner: PhantomData })
    }

    #[inline]
    fn header(&self) -> &Header {
        // SAFETY: the header lives as long as any `Value` or `Loan` of it, and is written only on the owner core, never
        // while this borrow is used: `len` and `cap` through a unique `&mut Value`, the count by loans, the expiry also
        // while lent (`set_expiry`).
        unsafe { self.ptr.as_ref() }
    }

    /// Start of the bytes, mutable. Only for a unique value (`refs == 1`) or a fresh one.
    #[inline]
    pub(crate) fn data_mut(&mut self) -> *mut u8 {
        // SAFETY: the bytes follow the header in the same allocation.
        unsafe { self.ptr.as_ptr().cast::<u8>().add(HEADER) }
    }

    /// When the key expires: milliseconds since the Unix epoch, 0 for never.
    #[inline]
    pub fn expiry(&self) -> u64 {
        self.header().expiry
    }

    /// Whether the value has expired at `now`: its key then reads as absent.
    #[inline]
    pub fn is_expired(&self, now: u64) -> bool {
        expired(self.expiry(), now)
    }

    /// Changes the expiry (0: none) in place, also while the value is lent: the bytes stay as they are, and other
    /// cores read only those and the length.
    #[inline]
    pub fn set_expiry(&mut self, expiry: u64) {
        // SAFETY: owner-core only; `&mut self` rules out a header borrow through this value. A loan of it, here or on
        // another core, reads `len` and the bytes through raw pointers, never this field.
        unsafe { (*self.ptr.as_ptr()).expiry = expiry };
    }

    /// Sets the length after writing the bytes through [`data_mut`](Self::data_mut).
    ///
    /// # Safety
    ///
    /// The value is unique, `len` is at most its capacity, and its first `len` bytes are initialized (as `u8`s, or as
    /// `repr(C)` records the caller alone reads back).
    pub(crate) unsafe fn set_len(&mut self, len: usize) {
        debug_assert!(len <= self.capacity());
        // SAFETY: from the caller; owner-core only. The capacity, and so `len`, fits a `u32`.
        unsafe { (*self.ptr.as_ptr()).len = len as u32 };
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        let h = self.header();
        // SAFETY: `len` bytes after the header are initialized; nobody writes them while a shared borrow of the value
        // exists (writers need `&mut Value` and a unique count).
        unsafe { slice::from_raw_parts(self.ptr.as_ptr().cast::<u8>().add(HEADER), h.len as usize) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.header().len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes reserved for the string.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.header().cap as usize
    }

    /// Heap bytes this value takes (header and capacity).
    #[inline]
    pub fn footprint(&self) -> usize {
        HEADER + self.capacity()
    }

    /// Loans outstanding.
    #[inline]
    pub fn loans(&self) -> usize {
        self.header().refs as usize - 1
    }

    /// The capacity `try_append` of `extra` bytes leaves (`None`: unchanged allocation; `Err`: past [`MAX_CAP`]):
    /// growth at least doubles the capacity ([`grown`]); a lent value is copied at its current capacity if that is
    /// enough.
    fn append_capacity(&self, extra: usize) -> Result<Option<usize>, AllocError> {
        let need = self.len().checked_add(extra).ok_or(AllocError)?;
        if need <= self.capacity() {
            return Ok(if self.loans() > 0 { Some(self.capacity()) } else { None });
        }
        grown(need, self.capacity()).map(Some)
    }

    /// The heap footprint after `try_append` of `extra` bytes would succeed.
    pub fn footprint_after_append(&self, extra: usize) -> Result<usize, AllocError> {
        Ok(self.append_capacity(extra)?.map_or(self.footprint(), |cap| HEADER + cap))
    }

    /// The heap footprint after `try_assign` of `len` bytes would succeed ([`footprint_of`](Self::footprint_of) if it
    /// allocates).
    pub fn footprint_after_assign(&self, len: usize) -> usize {
        if self.loans() > 0 || len > self.capacity() { Value::footprint_of(len) } else { self.footprint() }
    }

    /// The heap footprint of `try_from_slice` of `len` bytes; `usize::MAX` past [`MAX_CAP`], where it fails.
    pub fn footprint_of(len: usize) -> usize {
        if len > MAX_CAP { usize::MAX } else { HEADER + len.max(MIN_CAP) }
    }

    /// Makes this value unique (copying it, expiry included, if lent) with room for `extra` more bytes
    /// (`append_capacity`). On failure nothing changed.
    fn reserve(&mut self, extra: usize) -> Result<(), AllocError> {
        let len = self.len();
        let Some(cap) = self.append_capacity(extra)? else { return Ok(()) };
        let mut fresh = Value::with_capacity(cap)?;
        // SAFETY: `fresh` holds `cap >= len` bytes and is a different allocation.
        unsafe {
            core::ptr::copy_nonoverlapping(self.as_slice().as_ptr(), fresh.data_mut(), len);
            fresh.set_len(len);
        }
        fresh.set_expiry(self.expiry());
        // Drops our reference to the old allocation (freed unless lent).
        *self = fresh;
        Ok(())
    }

    /// Appends `data` (copy-on-write if lent); the expiry stays.
    pub fn try_append(&mut self, data: &[u8]) -> Result<(), AllocError> {
        self.reserve(data.len())?;
        let len = self.len();
        // SAFETY: unique after `reserve`, with room for `len + data.len()` bytes; `data` cannot point into this value
        // (a caller holding a borrow of it could not pass `&mut self`).
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), self.data_mut().add(len), data.len());
            self.set_len(len + data.len());
        }
        Ok(())
    }

    /// Appends `data` only if that needs no allocation (the value is unique and has the room): whether it did. Never
    /// fails otherwise, so a logged APPEND (`Store::append_logged`) can apply it after its record is written.
    pub fn append_in_place(&mut self, data: &[u8]) -> bool {
        if self.loans() > 0 || self.capacity() - self.len() < data.len() {
            return false;
        }
        let len = self.len();
        // SAFETY: unique, with room for `len + data.len()` bytes (checked above); `data` is not inside this value (see
        // `try_append`).
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), self.data_mut().add(len), data.len());
            self.set_len(len + data.len());
        }
        true
    }

    /// A new value holding this one's bytes followed by `data`, with `try_append`'s capacity rule (at least doubling,
    /// so repeated appends stay amortized) and its expiry. This value is unchanged.
    pub fn try_concat(&self, data: &[u8]) -> Result<Value, AllocError> {
        let len = self.len();
        let cap = self.append_capacity(data.len())?.unwrap_or(self.capacity());
        let mut fresh = Value::with_capacity(cap.max(len + data.len()))?;
        // SAFETY: `fresh` holds at least `len + data.len()` bytes and is a different allocation from both sources.
        unsafe {
            core::ptr::copy_nonoverlapping(self.as_slice().as_ptr(), fresh.data_mut(), len);
            core::ptr::copy_nonoverlapping(data.as_ptr(), fresh.data_mut().add(len), data.len());
            fresh.set_len(len + data.len());
        }
        fresh.set_expiry(self.expiry());
        Ok(fresh)
    }

    /// A new value holding `a` followed by `b` (an APPEND whose base is not in the store: copied from a frozen store
    /// or a table), with exactly their length as capacity (at least `MIN_CAP`) and no expiry: the caller sets the
    /// base's.
    pub fn try_concat_slices(a: &[u8], b: &[u8]) -> Result<Value, AllocError> {
        let len = a.len().checked_add(b.len()).ok_or(AllocError)?;
        let mut v = Value::with_capacity(len.max(MIN_CAP))?;
        // SAFETY: the capacity holds `len` bytes; a fresh allocation does not overlap `a` or `b`.
        unsafe {
            core::ptr::copy_nonoverlapping(a.as_ptr(), v.data_mut(), a.len());
            core::ptr::copy_nonoverlapping(b.as_ptr(), v.data_mut().add(a.len()), b.len());
            v.set_len(len);
        }
        Ok(v)
    }

    /// Replaces the contents with `data`, reusing the allocation when it is unique and large enough (copy-on-write
    /// otherwise); the expiry stays. Used for INCR's decimal result.
    pub fn try_assign(&mut self, data: &[u8]) -> Result<(), AllocError> {
        if self.loans() > 0 || data.len() > self.capacity() {
            let mut fresh = Value::try_from_slice(data)?;
            fresh.set_expiry(self.expiry());
            *self = fresh;
            return Ok(());
        }
        // SAFETY: unique, with room for `data.len()` bytes; `data` is not inside this value (see `try_append`).
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), self.data_mut(), data.len());
            self.set_len(data.len());
        }
        Ok(())
    }

    /// Lends the bytes: they stay allocated and unchanged until the loan is released ([`Loan::release`]), whatever
    /// happens to the value meanwhile (it may be overwritten, deleted or flushed).
    #[inline]
    pub fn lend(&self) -> Loan {
        // SAFETY: owner-core only (not `Sync`); no reference to the header is held across this write.
        unsafe {
            let h = self.ptr.as_ptr();
            let Some(refs) = (*h).refs.checked_add(1) else { too_many_loans() };
            (*h).refs = refs;
        }
        Loan { ptr: self.ptr, _owner: PhantomData }
    }

    /// The value as a loan without a new reference (the value's own reference becomes the loan's): for a value taken
    /// out of the store (GETSET's old value).
    #[inline]
    pub fn into_loan(self) -> Loan {
        let loan = Loan { ptr: self.ptr, _owner: PhantomData };
        core::mem::forget(self);
        loan
    }
}

/// Drops one reference to `ptr`'s allocation; frees it at zero.
///
/// # Safety
///
/// `ptr` is a live value header and the caller gives up one reference it owns.
unsafe fn unref(ptr: NonNull<Header>) {
    // SAFETY: forwarded from the caller; owner-core only.
    unsafe {
        let h = ptr.as_ptr();
        (*h).refs -= 1;
        if (*h).refs == 0 {
            let cap = (*h).cap as usize;
            // The layout was valid when allocated.
            let layout = Layout::from_size_align_unchecked(HEADER + cap, ALIGN);
            dealloc(h.cast(), layout);
        }
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        // SAFETY: the value owns one reference.
        unsafe { unref(self.ptr) }
    }
}

impl core::fmt::Debug for Value {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Value")
            .field("len", &self.len())
            .field("loans", &self.loans())
            .field("expiry", &self.expiry())
            .finish()
    }
}

/// A reference to a value's bytes that keeps them alive and unchanged (module docs). Not dropped automatically:
/// it must be released exactly once, on the owner core ([`Loan::release`]); one never released leaks the value.
#[must_use = "a loan must be released, or the value leaks"]
pub struct Loan {
    ptr: NonNull<Header>,
    _owner: PhantomData<*mut Header>,
}

impl Loan {
    /// The lent bytes (valid until the loan is released).
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the loan holds a reference, so the allocation is live; the bytes and length of a value
        // with loans are never written (copy-on-write), so they are initialized and unchanged. Only those are read:
        // the owner may change the expiry meanwhile.
        unsafe {
            let h = self.ptr.as_ptr();
            slice::from_raw_parts(h.cast::<u8>().add(HEADER), (*h).len as usize)
        }
    }

    /// The loan as one word, to carry to another core and back ([`from_raw`](Self::from_raw)).
    #[inline]
    pub fn into_raw(self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// Rebuilds a loan from [`into_raw`](Self::into_raw).
    ///
    /// # Safety
    ///
    /// `raw` came from `into_raw` and is used once (the loan it was is not released yet and not rebuilt elsewhere), on
    /// the value's owner core, after every reader of the bytes through raw pointers is done with them.
    #[inline]
    pub unsafe fn from_raw(raw: usize) -> Loan {
        // SAFETY: from the caller: a live header pointer, never null.
        Loan { ptr: unsafe { NonNull::new_unchecked(raw as *mut Header) }, _owner: PhantomData }
    }

    /// The loan's reference as a value's (the reverse of [`Value::into_loan`]).
    #[inline]
    pub(crate) fn into_value(self) -> Value {
        Value { ptr: self.ptr, _owner: PhantomData }
    }

    /// Gives the reference back; the bytes are freed if nothing else holds them. A `Loan` exists only on its owner
    /// core (it is not `Send`; [`from_raw`](Self::from_raw) requires it), where the count lives.
    #[inline]
    pub fn release(self) {
        // SAFETY: the loan owns one reference, and this is the owner core.
        unsafe { unref(self.ptr) }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    /// The count of loans never wraps: the last one it holds is lent, the next one panics and changes nothing.
    #[test]
    fn a_loan_past_the_count_panics() {
        let v = Value::try_from_slice(b"lent").unwrap();
        // SAFETY: the test owns the value on one thread; no reference to the header is held across the write. The count
        // says more loans than exist: it is set back below, before anything is released.
        let set = |refs: u32| unsafe { (*v.ptr.as_ptr()).refs = refs };
        set(u32::MAX - 1);
        let last = v.lend();
        assert_eq!(v.loans(), u32::MAX as usize - 1);
        let next = catch_unwind(AssertUnwindSafe(|| v.lend().into_raw()));
        let refs = v.header().refs;
        // The value and `last`; before any assertion, whose unwinding drops the value.
        set(2);
        let panic = next.expect_err("lent past the count");
        assert!(panic.downcast_ref::<&str>().is_some_and(|m| m.contains("lent 2^32 times")));
        assert_eq!((refs, last.as_slice()), (u32::MAX, &b"lent"[..]));
        last.release();
        assert_eq!((v.loans(), v.as_slice()), (0, &b"lent"[..]));
    }
}
