//! MGET's part of one core (`Op::GetMany`, roadmap 8.1c): the values of the keys this store owns, in request order, in
//! one heap block that goes to the requester as one loan.
//!
//! **The block.** A [`Part`] is a [`Value`] whose bytes are a head (the number of items, the bytes charged for values
//! read from tables), then one [`Item`] per owned key, then the bytes of the small values. A value of at most
//! [`COPY_MAX`] bytes is copied there; a larger one is lent where it is (the item keeps the loan), so it is neither
//! copied nor affected by later writes. The items are reserved up front; the copied bytes grow the block (fallibly), so
//! until it is complete their items keep offsets, then pointers. A large block whose last doubling was not needed is
//! copied to its size at the end ([`TRIM_FROM`]).
//!
//! **The charge.** A part remembers what its core charged for it: the values read from tables (told by the caller) and
//! the block itself ([`Part::block_cost`]). [`release`] returns it.
//!
//! **One loan for all.** [`Part::into_raw`] gives one word for the whole part: the block's loan with bit 0 set (a loan
//! word is an aligned address). [`release`] takes either kind of word and gives back everything behind it, on the
//! owner.
//!
//! **Values below the memtables.** A key no memtable has comes from [`Reads`], the values the caller read from the
//! tables; [`gather`] asks for a missing one by its index ([`GatherError::Read`]). It only lends from the list or
//! copies, so asking for one more read loses nothing: the caller keeps every value it read.
//!
//! **Expiry** (ADR 0013) is judged when the part is gathered, also for a value read earlier (the [`Value`] in
//! [`Reads`] carries its table's expiry): an expired one is nil.

use alloc::vec::Vec;
use core::{mem::ManuallyDrop, ptr, slice};

use crate::{
    Found, Memtables, Older,
    exec::KeyList,
    heap_cost,
    value::{ALIGN, AllocError, Loan, Value},
};

/// Values up to this many bytes are copied into the part's block; larger ones are lent.
pub const COPY_MAX: usize = 256;
/// Bytes per item the block first has room for, for the copied values.
const COPY_GUESS: usize = 64;
/// Blocks that cost more than this are trimmed: the heap takes them in page runs of a power of two, so a doubling that
/// went just past what was needed doubles the memory. Smaller ones are not worth another allocation and copy
/// (miri, slow on large blocks, trims small ones).
const TRIM_FROM: usize = if cfg!(miri) { 1 << 10 } else { 64 << 10 };
/// The bit of a release word that marks a part.
const PART: usize = 1;

const _: () = assert!(ALIGN > PART, "a loan word leaves bit 0 free");
const _: () = assert!(ALIGN >= align_of::<Item>() && ALIGN >= align_of::<Head>());
const _: () = assert!(size_of::<Head>().is_multiple_of(align_of::<Item>()));

/// The value of one key of a part: `len` bytes at `ptr`, or nil (`ptr` null).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Item {
    pub ptr: *const u8,
    pub len: usize,
    /// The loan of a lent value (0: nil, or copied into the block).
    raw: usize,
}

impl Item {
    pub const NIL: Item = Item { ptr: ptr::null(), len: 0, raw: 0 };

    #[inline]
    pub fn is_nil(&self) -> bool {
        self.ptr.is_null()
    }
}

#[repr(C)]
struct Head {
    items: usize,
    /// What the part is charged (module docs); [`release`] returns it.
    charge: usize,
}

const HEAD: usize = size_of::<Head>();

/// Why [`gather`] gave no part. Nothing is lent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatherError {
    /// Key `i` is in no memtable and not in the [`Reads`]: read it from the tables, add it, run it again.
    Read(usize),
    Oom,
}

impl From<AllocError> for GatherError {
    fn from(_: AllocError) -> GatherError {
        GatherError::Oom
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The part

/// A core's part of an MGET (module docs). Dropped on its owner: every loan in it goes back.
pub struct Part {
    /// Unique, its first `HEAD + items * size_of::<Item>()` bytes initialized.
    block: Value,
}

/// A part on its way to the requester.
#[derive(Clone, Copy, Debug)]
pub struct RawPart {
    pub items: *const Item,
    pub n: usize,
    /// For [`release`], on the owner.
    pub raw: usize,
}

impl Part {
    /// A part of `n` nil items, with room for some copied bytes.
    fn new(n: usize, charge: usize) -> Result<Part, AllocError> {
        let fixed = n.checked_mul(size_of::<Item>()).and_then(|b| b.checked_add(HEAD)).ok_or(AllocError)?;
        let mut block = Value::with_capacity(fixed.saturating_add(n.saturating_mul(COPY_GUESS)))?;
        let p = block.data_mut();
        // SAFETY: the fresh block holds `fixed` bytes; its data is aligned for a `Head` and, `HEAD` bytes on, for
        // `Item`s (const asserts above).
        unsafe {
            p.cast::<Head>().write(Head { items: n, charge });
            let items = p.add(HEAD).cast::<Item>();
            for i in 0..n {
                items.add(i).write(Item::NIL);
            }
            block.set_len(fixed);
        }
        Ok(Part { block })
    }

    fn head(&self) -> &Head {
        // SAFETY: a part's block begins with its head, written in `new` and changed only through `&mut self`.
        unsafe { &*self.block.as_slice().as_ptr().cast::<Head>() }
    }

    /// What this part is charged: for the values read from tables ([`gather`]'s `charge`) and its block.
    pub fn charge(&self) -> usize {
        self.head().charge
    }

    /// Heap bytes the block takes: the share of [`charge`](Self::charge) the caller did not know before.
    pub fn block_cost(&self) -> usize {
        heap_cost(self.block.footprint())
    }

    pub fn items(&self) -> &[Item] {
        let n = self.head().items;
        // SAFETY: `new` wrote `n` items after the head; they are written only through `&mut self`.
        unsafe { slice::from_raw_parts(self.block.as_slice().as_ptr().add(HEAD).cast::<Item>(), n) }
    }

    /// Sets item `k` (`k < n`).
    fn set(&mut self, k: usize, item: Item) {
        assert!(k < self.head().items, "kv: an MGET part has more values than keys");
        // SAFETY: `k` is below the items `new` wrote; the block is unique (a `Part` never lends it while it is built).
        unsafe { self.block.data_mut().add(HEAD).cast::<Item>().add(k).write(item) };
    }

    /// Item `k` becomes `v`: a copy (its place kept as an offset until [`finish`](Self::finish)), or a loan.
    fn put(&mut self, k: usize, v: &Value) -> Result<(), AllocError> {
        let len = v.len();
        if len > COPY_MAX {
            let loan = v.lend();
            let ptr = loan.as_slice().as_ptr();
            self.set(k, Item { ptr, len, raw: loan.into_raw() });
        } else {
            // Never 0: the head and the items come first.
            let at = self.block.len();
            self.block.try_append(v.as_slice())?;
            self.set(k, Item { ptr: ptr::without_provenance(at), len, raw: 0 });
        }
        Ok(())
    }

    /// A large block with room to spare becomes one of its size, if the heap has it.
    fn trim(&mut self) {
        let cost = self.block_cost();
        if cost > TRIM_FROM
            && heap_cost(Value::footprint_of(self.block.len())) < cost
            && let Ok(exact) = Value::try_from_slice(self.block.as_slice())
        {
            // The items moved with their loans; the old block is freed as bytes.
            self.block = exact;
        }
    }

    /// The copied values' offsets become pointers: the block does not move any more. Its cost joins the charge.
    fn finish(mut self) -> Part {
        self.trim();
        let n = self.head().items;
        let cost = self.block_cost();
        // SAFETY: the block begins with its head and is unique.
        unsafe { (*self.block.data_mut().cast::<Head>()).charge += cost };
        let base = self.block.data_mut();
        for k in 0..n {
            // SAFETY: as in `set`; an offset of `put` lies in the block (or at its end, for an empty value).
            unsafe {
                let item = base.add(HEAD).cast::<Item>().add(k);
                if (*item).raw == 0 && !(*item).ptr.is_null() {
                    (*item).ptr = base.add((*item).ptr.addr());
                }
            }
        }
        self
    }

    /// Lends the whole part as one word (module docs): it must reach [`release`] once, or the part leaks.
    pub fn into_raw(self) -> RawPart {
        let n = self.head().items;
        let me = ManuallyDrop::new(self);
        // SAFETY: `me` is never used or dropped again: the block moves out of it once.
        let loan = unsafe { ptr::read(&me.block) }.into_loan();
        // SAFETY: the items lie `HEAD` bytes into the block.
        let items = unsafe { loan.as_slice().as_ptr().add(HEAD) }.cast::<Item>();
        RawPart { items, n, raw: loan.into_raw() | PART }
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        for item in self.items() {
            if item.raw != 0 {
                // SAFETY: the item's own loan (`put`), given back once: here, when the part ends.
                unsafe { Loan::from_raw(item.raw) }.release();
            }
        }
    }
}

/// Gives back what a release word stands for: one value's loan ([`Loan::into_raw`]) or a whole part
/// ([`Part::into_raw`]). Returns the bytes the part was charged (0 for a loan).
///
/// # Safety
///
/// As [`Loan::from_raw`]: `raw` came from one of the two, is used once, on the owner core, after every reader of the
/// bytes (and of the items) is done with them.
#[inline]
pub unsafe fn release(raw: usize) -> usize {
    // SAFETY: from the caller; without the mark it is the block's own loan word.
    let loan = unsafe { Loan::from_raw(raw & !PART) };
    if raw & PART == 0 {
        loan.release();
        return 0;
    }
    let part = Part { block: loan.into_value() };
    part.charge()
}

// ---------------------------------------------------------------------------------------------------------------------
// Values read from the tables

/// What the tables say about one key.
enum Read {
    Absent,
    Value(Value),
    /// The same key as the one at this index, which has a state of its own (never another `Same`).
    Same(usize),
}

/// What the tables say about the keys of one MGET that no memtable has, by key index (module docs).
#[derive(Default)]
pub struct Reads {
    /// Ascending by index.
    list: Vec<(usize, Read)>,
}

impl Reads {
    pub const fn new() -> Reads {
        Reads { list: Vec::new() }
    }

    fn find(&self, i: usize) -> Result<usize, usize> {
        // Mostly added in order: past the end without a search.
        match self.list.last() {
            Some((last, _)) if *last >= i => self.list.binary_search_by_key(&i, |(j, _)| *j),
            _ => Err(self.list.len()),
        }
    }

    /// Whether key `i`'s state is known.
    pub fn has(&self, i: usize) -> bool {
        self.find(i).is_ok()
    }

    /// Key `i` has `value` in the tables, with the expiry it has there (`None`: absent or deleted there).
    pub fn insert(&mut self, i: usize, value: Option<Value>) -> Result<(), AllocError> {
        self.put(i, value.map_or(Read::Absent, Read::Value))
    }

    fn put(&mut self, i: usize, read: Read) -> Result<(), AllocError> {
        match self.find(i) {
            Ok(at) => self.list[at].1 = read,
            Err(at) => {
                self.list.try_reserve(1).map_err(|_| AllocError)?;
                self.list.insert(at, (i, read));
            }
        }
        Ok(())
    }

    /// Key `i`'s state, `at` being where the last lookup of a lower index ended: `None` if not known.
    fn get(&self, at: &mut usize, i: usize) -> Option<Option<&Value>> {
        while self.list.get(*at).is_some_and(|(j, _)| *j < i) {
            *at += 1;
        }
        let (_, read) = self.list.get(*at).filter(|(j, _)| *j == i)?;
        let read = match read {
            Read::Same(j) => &self.list[self.find(*j).ok()?].1,
            r => r,
        };
        match read {
            Read::Absent => Some(None),
            Read::Value(v) => Some(Some(v)),
            Read::Same(_) => None,
        }
    }
}

/// An MGET's owned keys by hash: finds the other mentions of a key without comparing it with every other one.
pub struct Mentions {
    by_hash: Vec<(u64, usize)>,
}

impl Mentions {
    pub fn new(keys: &dyn KeyList) -> Result<Mentions, AllocError> {
        let mut by_hash = Vec::new();
        by_hash.try_reserve_exact(owned(keys)).map_err(|_| AllocError)?;
        by_hash.extend((0..keys.count()).filter_map(|i| keys.key(i).map(|(hash, _)| (hash, i))));
        by_hash.sort_unstable();
        Ok(Mentions { by_hash })
    }

    /// Whether another mention of key `i` was read already: `i` then shares its state (read and charged once).
    pub fn share(&self, keys: &dyn KeyList, reads: &mut Reads, i: usize) -> Result<bool, AllocError> {
        let Some((hash, key)) = keys.key(i) else { return Ok(false) };
        let from = self.by_hash.partition_point(|(h, _)| *h < hash);
        for &(_, j) in self.by_hash[from..].iter().take_while(|(h, _)| *h == hash) {
            if j == i || keys.key(j).is_none_or(|(_, k)| k != key) {
                continue;
            }
            if let Ok(at) = reads.find(j) {
                let root = if let Read::Same(root) = reads.list[at].1 { root } else { j };
                reads.put(i, Read::Same(root))?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Gathering

/// How many of `keys` this store owns.
fn owned(keys: &dyn KeyList) -> usize {
    (0..keys.count()).filter(|&i| keys.key(i).is_some()).count()
}

/// The values of the keys this store owns, in request order, each from the newest place that has the key: the active
/// store, a frozen one, then `reads`; nil if that value has expired at `now`. `charge` is what the caller charged for
/// the values in `reads`; the part's own block is added to it ([`Part::block_cost`]), and the caller charges that too
/// or drops the part. On an error nothing stays lent, and `reads` is as it was.
pub fn gather(
    mem: &Memtables,
    keys: &dyn KeyList,
    reads: &Reads,
    charge: usize,
    now: u64,
) -> Result<Part, GatherError> {
    let mut part = Part::new(owned(keys), charge)?;
    let (mut k, mut at) = (0, 0);
    for i in 0..keys.count() {
        let Some((hash, key)) = keys.key(i) else { continue };
        let value = match mem.active.lookup_at(hash, key, now) {
            Found::Value(v) => Some(v),
            Found::Tombstone => None,
            Found::Missing => match Memtables::below(&mem.frozen, mem.older, hash, key, now) {
                Some(Older::Frozen(v)) => Some(v),
                // `below` looks at memory only: never a table's bytes.
                Some(Older::Absent | Older::Table { .. }) => None,
                None => reads.get(&mut at, i).ok_or(GatherError::Read(i))?.filter(|v| !v.is_expired(now)),
            },
        };
        if let Some(v) = value {
            part.put(k, v)?;
        }
        k += 1;
    }
    Ok(part.finish())
}
