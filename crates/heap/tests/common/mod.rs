//! A page source over `std`'s allocator for the host tests (also included by the unit tests in `src/tests.rs`). It
//! counts the pages it has out, so tests can check the heap gave memory back.

#![allow(dead_code)]

use std::{
    alloc::{Layout, alloc, dealloc},
    sync::atomic::{AtomicUsize, Ordering},
};

use heap::{PAGE_SIZE, Source};

/// Order of the largest run the host source serves (64 MiB, as the kernel's LLFree).
pub const HOST_MAX_ORDER: u32 = 14;

#[derive(Default)]
pub struct HostPages {
    /// Pages handed out and not given back.
    pub pages_out: AtomicUsize,
    /// Calls to `alloc_pages` that returned memory, per order class: chunks (order 9) and others.
    pub chunk_allocs: AtomicUsize,
    pub chunk_frees: AtomicUsize,
    /// Refuse every allocation (out-of-memory tests).
    pub exhausted: std::sync::atomic::AtomicBool,
}

impl HostPages {
    pub const fn new() -> HostPages {
        HostPages {
            pages_out: AtomicUsize::new(0),
            chunk_allocs: AtomicUsize::new(0),
            chunk_frees: AtomicUsize::new(0),
            exhausted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn pages_out(&self) -> usize {
        self.pages_out.load(Ordering::SeqCst)
    }

    fn layout(order: u32) -> Layout {
        let size = PAGE_SIZE << order;
        Layout::from_size_align(size, size).unwrap()
    }
}

// SAFETY: `std`'s allocator returns distinct, size-aligned blocks of the requested size, from any thread.
unsafe impl Source for HostPages {
    const MAX_ORDER: u32 = HOST_MAX_ORDER;

    fn alloc_pages(&self, order: u32) -> *mut u8 {
        assert!(order <= HOST_MAX_ORDER, "the heap asked for order {order}");
        if self.exhausted.load(Ordering::SeqCst) {
            return std::ptr::null_mut();
        }
        // SAFETY: the layout has a non-zero size.
        let p = unsafe { alloc(Self::layout(order)) };
        if !p.is_null() {
            self.pages_out.fetch_add(1 << order, Ordering::SeqCst);
            if order == heap::CHUNK_ORDER {
                self.chunk_allocs.fetch_add(1, Ordering::SeqCst);
            }
        }
        p
    }

    unsafe fn free_pages(&self, ptr: *mut u8, order: u32) {
        self.pages_out.fetch_sub(1 << order, Ordering::SeqCst);
        if order == heap::CHUNK_ORDER {
            self.chunk_frees.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: `ptr` came from `alloc_pages(order)`, i.e. `alloc` with this layout.
        unsafe { dealloc(ptr, Self::layout(order)) }
    }
}
