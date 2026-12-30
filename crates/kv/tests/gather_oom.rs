//! `kv::gather` when the heap refuses an allocation, whichever one: `Oom`, nothing lent, the values read still there.
//! In a test binary of its own for its allocator.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use kv::{
    Memtables, Value,
    exec::KeyList,
    gather::{GatherError, Mentions, Reads, gather, release},
};

thread_local! {
    /// Allocations of this thread that still succeed (`usize::MAX`: all).
    static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
}

struct Failing;

// SAFETY: `System`'s blocks, or null, which `GlobalAlloc` allows.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let left = LEFT.with(Cell::get);
        if left == 0 {
            return std::ptr::null_mut();
        }
        if left != usize::MAX {
            LEFT.with(|l| l.set(left - 1));
        }
        // SAFETY: from the caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: from the caller: a block of `alloc`, which is `System`'s.
        unsafe { System.dealloc(p, layout) }
    }
}

#[global_allocator]
static HEAP: Failing = Failing;

/// `f` with only its first `n` allocations allowed.
fn limited<R>(n: usize, f: impl FnOnce() -> R) -> R {
    LEFT.with(|l| l.set(n));
    let r = f();
    LEFT.with(|l| l.set(usize::MAX));
    r
}

struct Keys(Vec<Vec<u8>>);

impl KeyList for Keys {
    fn count(&self) -> usize {
        self.0.len()
    }
    fn key(&self, i: usize) -> Option<(u64, &[u8])> {
        Some((u64::from(self.0[i][0]), &self.0[i]))
    }
}

#[test]
fn a_refused_allocation_leaves_nothing_lent() {
    let mut mem = Memtables::new(1 << 20);
    let keys = Keys((0..20u8).map(|i| vec![i]).collect());
    for i in 0..19u8 {
        let v = vec![i; if i % 3 == 0 { 600 } else { 250 }];
        mem.active_mut().set(u64::from(i), &[i], &v, kv::Cond::Always).unwrap();
    }
    mem.set_tables(true);
    let mut reads = Reads::new();
    assert!(limited(0, || Mentions::new(&keys)).is_err());
    let value = Value::try_from_slice(&[9; 500]).unwrap();
    assert!(limited(0, || reads.insert(19, Some(value))).is_err());
    assert!(!reads.has(19));
    reads.insert(19, Some(Value::try_from_slice(&[9; 500]).unwrap())).unwrap();
    let lent = |mem: &Memtables| mem.active().iter().map(|(_, v)| v.loans()).sum::<usize>();
    let mut refused = 0;
    let part = loop {
        match limited(refused, || gather(&mem, &keys, &reads, 3, 0)) {
            Ok(part) => break part,
            Err(e) => assert_eq!(e, GatherError::Oom),
        }
        assert_eq!(lent(&mem), 0, "allocation {refused} refused");
        refused += 1;
    };
    // The block, then its growth.
    assert!(refused >= 2, "only {refused} allocations");
    assert_eq!(lent(&mem), 7);
    let charge = 3 + part.block_cost();
    let raw = part.into_raw();
    // SAFETY: given back once, unread.
    assert_eq!(unsafe { release(raw.raw) }, charge);
    assert_eq!(lent(&mem), 0);
}
