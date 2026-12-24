//! Loom model checks of the remote-free stack's memory ordering: every interleaving of freer threads pushing blocks and
//! the owner taking the stack must return each block exactly once, and a freer's last write to a block (and the link
//! the push writes into it) must happen before the owner reads it. Run with
//! `RUSTFLAGS="--cfg loom" cargo test -p heap --release --tests` (the `loom` stage of `cargo xtask ci`).

#![cfg(loom)]

use loom::{cell::UnsafeCell, model::Builder, thread};

use heap::remote::{Block, RemoteStack};

fn model(f: impl Fn() + Sync + Send + 'static) {
    Builder::new().check(f);
}

/// A block with a payload the freer writes before pushing (its last use) and the owner reads after taking it.
#[repr(C)]
struct Item {
    block: Block,
    payload: UnsafeCell<u32>,
}

/// Leaked so threads (`'static`) can use it; plain `Box::leak` (loom's leak check covers only its own `Arc`s).
fn leak<T>(t: T) -> &'static T {
    Box::leak(Box::new(t))
}

fn item_ptr(item: &'static Item) -> *mut Block {
    (item as *const Item).cast_mut().cast()
}

/// The owner's side: walks a taken chain, reads each payload, returns the payloads.
fn walk(mut b: *mut Block, out: &mut Vec<u32>) {
    while !b.is_null() {
        // SAFETY: `b` is an `Item` (its block is the first field) that `take` handed us: the swap synchronized with
        // its push, so its link and payload are readable (loom reports a race otherwise).
        unsafe {
            let item = &*(b as *const Item);
            out.push(item.payload.with(|p| *p));
            b = Block::next(b);
        }
    }
}

struct Ptr(*mut Block);
// SAFETY: the block is handed to the freer thread whole.
unsafe impl Send for Ptr {}

/// Two freers push while the owner takes repeatedly: each block comes back once, with the payload its freer wrote.
#[test]
fn concurrent_pushes_and_takes_return_each_block_once_with_its_payload() {
    model(|| {
        let stack: &'static RemoteStack = leak(RemoteStack::new());
        let items: Vec<&'static Item> =
            (0..2).map(|_| leak(Item { block: Block::new(), payload: UnsafeCell::new(0) })).collect();
        let freers: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, &item)| {
                let p = Ptr(item_ptr(item));
                thread::spawn(move || {
                    let p = p;
                    // The freer's last write to its block.
                    // SAFETY: the freer owns the item until the push.
                    item.payload.with_mut(|v| unsafe { *v = 100 + i as u32 });
                    // SAFETY: as above; the freer gives the block up.
                    unsafe { stack.push(p.0) };
                })
            })
            .collect();
        let mut got = Vec::new();
        while got.len() < 2 {
            walk(stack.take(), &mut got);
            thread::yield_now();
        }
        for f in freers {
            f.join().unwrap();
        }
        got.sort_unstable();
        assert_eq!(got, vec![100, 101]);
        assert!(stack.take().is_null(), "a block came back twice");
    });
}

/// A freer pushes two blocks in a row while the owner takes once in the middle: the chain links stay intact (the
/// second push links to whatever head it sees, including the empty one after a take).
#[test]
fn pushes_around_a_take_keep_the_chain() {
    model(|| {
        let stack: &'static RemoteStack = leak(RemoteStack::new());
        let items: Vec<&'static Item> =
            (0..3).map(|i| leak(Item { block: Block::new(), payload: UnsafeCell::new(i) })).collect();
        let ptrs: Vec<Ptr> = items.iter().map(|&it| Ptr(item_ptr(it))).collect();
        let mut ptrs = ptrs.into_iter();
        let (a, b, c) = (ptrs.next().unwrap(), ptrs.next().unwrap(), ptrs.next().unwrap());
        let freer = thread::spawn(move || {
            let (a, b) = (a, b);
            // SAFETY: the freer owns both blocks and gives them up.
            unsafe {
                stack.push(a.0);
                stack.push(b.0);
            }
        });
        // The owner frees one of its own blocks remotely too (any core may push), then takes.
        // SAFETY: the owner gives `c` up.
        unsafe { stack.push(c.0) };
        let mut got = Vec::new();
        walk(stack.take(), &mut got);
        freer.join().unwrap();
        walk(stack.take(), &mut got);
        got.sort_unstable();
        assert_eq!(got, vec![0, 1, 2]);
    });
}

/// The owner takes a block and reuses it at once (writes its link and payload, as a new allocation would) while a
/// second freer's push is in flight and may have read that block as the old head: the in-flight push must neither
/// read nor write the taken block (only its own block and the head), and its CAS must fail and retry on the new head,
/// so its own block is not lost and the reused one is not put back on the stack.
#[test]
fn a_taken_block_is_reused_while_another_push_is_in_flight() {
    model(|| {
        let stack: &'static RemoteStack = leak(RemoteStack::new());
        let x: &'static Item = leak(Item { block: Block::new(), payload: UnsafeCell::new(0) });
        let y: &'static Item = leak(Item { block: Block::new(), payload: UnsafeCell::new(0) });
        let (px, py) = (Ptr(item_ptr(x)), Ptr(item_ptr(y)));
        // Freer 1 pushes x; freer 2 pushes y; the owner takes and reuses whatever it got.
        let f1 = thread::spawn(move || {
            let px = px;
            // SAFETY: freer 1 owns x until the push.
            x.payload.with_mut(|v| unsafe { *v = 1 });
            // SAFETY: freer 1 gives x up.
            unsafe { stack.push(px.0) };
        });
        let f2 = thread::spawn(move || {
            let py = py;
            // SAFETY: freer 2 owns y until the push.
            y.payload.with_mut(|v| unsafe { *v = 2 });
            // SAFETY: freer 2 gives y up.
            unsafe { stack.push(py.0) };
        });
        let mut got = Vec::new();
        // Take until something came, reusing each block at once while the other push may still be in flight.
        while got.is_empty() {
            let mut b = stack.take();
            while !b.is_null() {
                // SAFETY: taken from the stack: ours to read and to reuse.
                unsafe {
                    let next = Block::next(b);
                    let item = &*(b as *const Item);
                    got.push(item.payload.with(|p| *p));
                    // Reuse: the new holder writes the whole block (link and payload).
                    Block::set_next(b, std::ptr::null_mut());
                    item.payload.with_mut(|p| *p = 99);
                    b = next;
                }
            }
            thread::yield_now();
        }
        f1.join().unwrap();
        f2.join().unwrap();
        walk(stack.take(), &mut got);
        got.sort_unstable();
        assert_eq!(got, vec![1, 2], "a block was lost or came back twice");
    });
}
