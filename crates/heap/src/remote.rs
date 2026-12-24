//! The remote-free stack: blocks freed on a core other than their owner, waiting for the owner to take them back.
//!
//! One stack per (owner core, size class). Any core pushes ([`RemoteStack::push`]); only the owner takes, and it takes
//! the whole stack at once ([`RemoteStack::take`]). The link to the next block lives in the free block itself (its
//! first 8 bytes), so a push writes only the block (which the freer owns until the push) and the head.
//!
//! # Memory ordering and ABA
//!
//! A push stores the current head into the block's link (a plain write: the block is the freer's), then CASes the head
//! from that value to the block (Release). The owner takes everything with one `swap(null, Acquire)` and walks the
//! chain. Every push is a read-modify-write of the head, so all earlier pushes are in the release sequence the swap
//! reads from: the swap synchronizes with every push it takes, and the owner's walk sees every link and every write
//! the freers made to their blocks before pushing them.
//!
//! The ABA immunity comes from having a **single consumer** that never pops single entries: a Treiber stack's ABA needs
//! a pop that reads `head.next`, loses the CPU while other pops and pushes recycle `head`, then CASes. Here nothing
//! but the owner's swap removes entries, and the swap does not depend on the old head's link. A push depends only on
//! the head still holding the value it linked to; the chain behind that value is valid whoever put it there. No tag
//! bits are needed. (The same argument as `crates/pool`'s remote-free stack, with pointers instead of indices.)

use core::ptr::null_mut;

use crate::sync::{AtomicPtr, Ordering};

/// A free block: its first 8 bytes link it into a free list (the owner's local list of a span, or a remote stack).
/// Every size class holds at least this much (16 bytes), and blocks are at least 16-byte aligned.
#[cfg(not(loom))]
#[repr(C)]
pub struct Block {
    next: *mut Block,
}

/// Under loom the link is a loom cell, so the models check that the owner's read of a link is ordered after the
/// freer's write.
#[cfg(loom)]
pub struct Block {
    next: loom::cell::UnsafeCell<*mut Block>,
}

impl Block {
    /// A detached block (loom models build their blocks with it).
    #[cfg(loom)]
    pub fn new() -> Block {
        Block { next: loom::cell::UnsafeCell::new(null_mut()) }
    }

    /// The block linked after `this`.
    ///
    /// # Safety
    /// `this` points to a free block whose link was written (by [`Block::set_next`]) and that the caller may read:
    /// its owner, or a core that took it from a remote stack.
    #[inline(always)]
    pub unsafe fn next(this: *const Block) -> *mut Block {
        #[cfg(not(loom))]
        // SAFETY: the caller guarantees `this` is a readable free block with its link written.
        unsafe {
            (&raw const (*this).next).read()
        }
        #[cfg(loom)]
        // SAFETY: as above; loom checks the read is ordered after the write.
        unsafe {
            (*this).next.with(|p| *p)
        }
    }

    /// Links `next` after `this`.
    ///
    /// # Safety
    /// `this` points to at least 8 writable bytes, 8-byte aligned, that the caller owns (a block it is freeing).
    #[inline(always)]
    pub unsafe fn set_next(this: *mut Block, next: *mut Block) {
        #[cfg(not(loom))]
        // SAFETY: the caller owns the block's first 8 bytes.
        unsafe {
            (&raw mut (*this).next).write(next)
        }
        #[cfg(loom)]
        // SAFETY: as above.
        unsafe {
            (*this).next.with_mut(|p| *p = next)
        }
    }
}

/// A lock-free multi-producer, single-consumer stack of free blocks (module docs).
#[repr(transparent)]
pub struct RemoteStack {
    head: AtomicPtr<Block>,
}

impl Default for RemoteStack {
    fn default() -> RemoteStack {
        RemoteStack::new()
    }
}

impl RemoteStack {
    /// An empty stack.
    #[cfg(not(loom))]
    pub const fn new() -> RemoteStack {
        RemoteStack { head: AtomicPtr::new(null_mut()) }
    }

    /// An empty stack (loom's atomics have no `const` constructor).
    #[cfg(loom)]
    pub fn new() -> RemoteStack {
        RemoteStack { head: AtomicPtr::new(null_mut()) }
    }

    /// Pushes `block` (any core; lock-free).
    ///
    /// # Safety
    /// `block` is a block the caller owns and gives up (it neither reads nor writes it afterwards), at least 8 bytes,
    /// 8-byte aligned, and not on any list.
    #[inline]
    pub unsafe fn push(&self, block: *mut Block) {
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            // SAFETY: the caller owns `block` until the CAS below succeeds.
            unsafe { Block::set_next(block, head) };
            // Release: publishes the link and the freer's last use of the block to the owner's Acquire swap.
            match self.head.compare_exchange_weak(head, block, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return,
                Err(current) => head = current,
            }
        }
    }

    /// Whether no block is waiting (one relaxed load; a snapshot).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::Relaxed).is_null()
    }

    /// Takes every block pushed so far (owner only): the first of a chain linked by [`Block::next`] and ended by null,
    /// or null. One relaxed load when the stack is empty.
    ///
    /// Only one core may call this for a given stack (its owner): a second consumer is still memory safe for the
    /// stack itself, but the blocks are the owner's to recycle.
    #[inline]
    pub fn take(&self) -> *mut Block {
        if self.is_empty() {
            return null_mut();
        }
        // Acquire: synchronizes with every push in the taken chain (module docs).
        self.head.swap(null_mut(), Ordering::Acquire)
    }
}
