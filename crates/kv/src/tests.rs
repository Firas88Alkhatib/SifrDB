//! Unit tests of the store and its values: each command's rules (Redis's INCR parsing and overflow, NX/XX, APPEND,
//! GETSET), loans surviving every change to their key, copy-on-write, and the memory cap. Run under miri too.

extern crate std;

use alloc::vec::Vec;

use super::{Cond, ENTRY_OVERHEAD, KvError, Store, Value, entry_cost, format_i64, heap_cost, value::HEADER};

/// A deliberately bad hash (the key's length): every key of one length collides, so equality decides.
fn h(key: &[u8]) -> u64 {
    key.len() as u64
}

const BIG: usize = 1 << 30;

#[test]
fn set_get_del_exists_strlen() {
    let mut s = Store::new(BIG);
    assert!(s.get(h(b"a"), b"a").is_none());
    assert_eq!(s.set(h(b"a"), b"a", b"1", Cond::Always), Ok(true));
    assert_eq!(s.set(h(b"b"), b"b", b"22", Cond::Always), Ok(true));
    assert_eq!(s.get(h(b"a"), b"a").map(Value::as_slice), Some(&b"1"[..]));
    assert_eq!(s.get(h(b"b"), b"b").map(Value::as_slice), Some(&b"22"[..]));
    assert_eq!(s.strlen(h(b"b"), b"b"), 2);
    assert_eq!(s.strlen(h(b"c"), b"c"), 0);
    assert!(s.exists(h(b"a"), b"a"));
    assert_eq!(s.len(), 2);
    assert!(s.del(h(b"a"), b"a"));
    assert!(!s.del(h(b"a"), b"a"));
    assert!(!s.exists(h(b"a"), b"a"));
    assert!(s.exists(h(b"b"), b"b"));
    assert_eq!(s.len(), 1);
    assert_eq!(s.used(), s.charged());
    // Binary keys and values, the empty key and value.
    assert_eq!(s.set(0, b"", b"", Cond::Always), Ok(true));
    assert_eq!(s.get(0, b"").map(Value::as_slice), Some(&b""[..]));
    let bin = [0u8, 13, 10, 255];
    assert_eq!(s.set(h(&bin), &bin, &bin, Cond::Always), Ok(true));
    assert_eq!(s.get(h(&bin), &bin).map(Value::as_slice), Some(&bin[..]));
}

#[test]
fn nx_and_xx() {
    let mut s = Store::new(BIG);
    assert_eq!(s.set(1, b"k", b"v", Cond::Xx), Ok(false));
    assert!(!s.exists(1, b"k"));
    assert_eq!(s.set(1, b"k", b"v", Cond::Nx), Ok(true));
    assert_eq!(s.set(1, b"k", b"w", Cond::Nx), Ok(false));
    assert_eq!(s.get(1, b"k").map(Value::as_slice), Some(&b"v"[..]));
    assert_eq!(s.set(1, b"k", b"x", Cond::Xx), Ok(true));
    assert_eq!(s.get(1, b"k").map(Value::as_slice), Some(&b"x"[..]));
}

#[test]
fn getset_returns_the_old_value() {
    let mut s = Store::new(BIG);
    assert!(s.getset(1, b"k", b"a").unwrap().is_none());
    let old = s.getset(1, b"k", b"bb").unwrap().unwrap();
    assert_eq!(old.as_slice(), b"a");
    assert_eq!(s.get(1, b"k").map(Value::as_slice), Some(&b"bb"[..]));
    assert_eq!(s.used(), s.charged());
}

#[test]
fn incr_follows_redis() {
    let mut s = Store::new(BIG);
    assert_eq!(s.incr_by(1, b"n", 1), Ok(1));
    assert_eq!(s.incr_by(1, b"n", 41), Ok(42));
    assert_eq!(s.incr_by(1, b"n", -50), Ok(-8));
    assert_eq!(s.get(1, b"n").map(Value::as_slice), Some(&b"-8"[..]));
    // Values that are not canonical integers (Redis `string2ll`).
    for bad in [&b""[..], b" 1", b"1 ", b"+1", b"01", b"-0", b"1.0", b"abc", b"99999999999999999999", b"-"] {
        s.set(2, b"x", bad, Cond::Always).unwrap();
        assert_eq!(s.incr_by(2, b"x", 1), Err(KvError::NotInteger), "{bad:?}");
        assert_eq!(s.get(2, b"x").map(Value::as_slice), Some(bad), "unchanged");
    }
    s.set(3, b"m", b"9223372036854775807", Cond::Always).unwrap();
    assert_eq!(s.incr_by(3, b"m", 1), Err(KvError::Overflow));
    assert_eq!(s.incr_by(3, b"m", -1), Ok(i64::MAX - 1));
    s.set(3, b"m", b"-9223372036854775808", Cond::Always).unwrap();
    assert_eq!(s.incr_by(3, b"m", -1), Err(KvError::Overflow));
    assert_eq!(s.incr_by(3, b"m", i64::MAX), Ok(-1));
    assert_eq!(s.incr_by(4, b"z", i64::MIN), Ok(i64::MIN));
    assert_eq!(s.get(4, b"z").map(Value::as_slice), Some(&b"-9223372036854775808"[..]));
    assert_eq!(s.used(), s.charged());
}

#[test]
fn append_grows_and_creates() {
    let mut s = Store::new(BIG);
    assert_eq!(s.append(1, b"k", b"ab"), Ok(2));
    assert_eq!(s.append(1, b"k", b""), Ok(2));
    let mut expect = Vec::from(&b"ab"[..]);
    for i in 0..200u8 {
        let chunk = [i; 7];
        expect.extend_from_slice(&chunk);
        assert_eq!(s.append(1, b"k", &chunk), Ok(expect.len()));
    }
    assert_eq!(s.get(1, b"k").map(Value::as_slice), Some(&expect[..]));
    // Amortized: the capacity at least doubles, so 200 appends reallocate O(log n) times.
    let cap = s.get(1, b"k").unwrap().capacity();
    assert!(cap >= expect.len() && cap < 4 * expect.len());
    assert_eq!(s.used(), s.charged());
}

/// A loan keeps its bytes alive and unchanged through every change to the key: overwrite, append (copy-on-write),
/// INCR, GETSET, DEL and FLUSHALL; the value stops being charged when it leaves the table.
#[test]
fn loans_survive_every_change() {
    let mut s = Store::new(BIG);
    s.set(1, b"k", b"12", Cond::Always).unwrap();
    let a = s.get(1, b"k").unwrap().lend();
    assert_eq!(s.get(1, b"k").unwrap().loans(), 1);
    s.append(1, b"k", b"3").unwrap();
    assert_eq!(a.as_slice(), b"12", "append copied on write");
    assert_eq!(s.get(1, b"k").unwrap().loans(), 0, "the copy is not lent");
    let b = s.get(1, b"k").unwrap().lend();
    s.incr_by(1, b"k", 1).unwrap();
    assert_eq!(b.as_slice(), b"123");
    assert_eq!(s.get(1, b"k").map(Value::as_slice), Some(&b"124"[..]));
    let c = s.get(1, b"k").unwrap().lend();
    s.set(1, b"k", b"x", Cond::Always).unwrap();
    let d = s.getset(1, b"k", b"y").unwrap().unwrap().into_loan();
    assert_eq!(d.as_slice(), b"x");
    let e = s.get(1, b"k").unwrap().lend();
    assert!(s.del(1, b"k"));
    assert_eq!(s.used(), 0);
    s.set(2, b"j", b"zz", Cond::Always).unwrap();
    let f = s.get(2, b"j").unwrap().lend();
    s.flush();
    assert_eq!((s.used(), s.len()), (0, 0));
    for (loan, want) in [(a, &b"12"[..]), (b, b"123"), (c, b"124"), (d, b"x"), (e, b"y"), (f, b"zz")] {
        assert_eq!(loan.as_slice(), want);
        // Through raw parts, as the kernel carries it across cores.
        let raw = loan.into_raw();
        // SAFETY: from `into_raw` just above, used once, on this (the owner) thread.
        unsafe { super::Loan::from_raw(raw) }.release();
    }
}

/// A unique value is changed in place (same allocation); a lent one is copied.
#[test]
fn copy_on_write_only_while_lent() {
    let mut v = Value::try_from_slice(b"hello").unwrap();
    let p = v.as_slice().as_ptr();
    v.try_append(b"!").unwrap();
    assert_eq!(v.as_slice().as_ptr(), p, "in place within capacity");
    v.try_assign(b"bye").unwrap();
    assert_eq!((v.as_slice(), v.as_slice().as_ptr()), (&b"bye"[..], p));
    let loan = v.lend();
    v.try_assign(b"BYE").unwrap();
    assert_ne!(v.as_slice().as_ptr(), p);
    assert_eq!((loan.as_slice(), v.as_slice()), (&b"bye"[..], &b"BYE"[..]));
    loan.release();
}

#[test]
fn footprint_predictions_match() {
    let mut v = Value::try_from_slice(b"abc").unwrap();
    assert_eq!(v.footprint(), Value::footprint_of(3));
    for extra in [0usize, 1, 5, 6, 100] {
        let predicted = v.footprint_after_append(extra).unwrap();
        v.try_append(&std::vec![b'x'; extra]).unwrap();
        assert_eq!(v.footprint(), predicted, "append {extra}");
        let loan = v.lend();
        let predicted = v.footprint_after_append(1).unwrap();
        v.try_append(b"y").unwrap();
        assert_eq!(v.footprint(), predicted, "lent append");
        loan.release();
        let predicted = v.footprint_after_assign(30);
        v.try_assign(&[b'z'; 30]).unwrap();
        assert_eq!(v.footprint(), predicted, "assign");
    }
    assert!(v.footprint_after_append(usize::MAX).is_err());
}

/// The cap: a write that would grow past it is refused (store unchanged), one that does not grow always passes, and
/// the charge is the sum of entry costs.
#[test]
fn memory_cap() {
    let cost = entry_cost(1, Value::footprint_of(10));
    assert_eq!(cost, ENTRY_OVERHEAD + 16 + heap::footprint(HEADER + 10, 8), "rounded to the heap's classes");
    let mut s = Store::new(2 * cost);
    assert_eq!(s.set(1, b"a", &[1; 10], Cond::Always), Ok(true));
    assert_eq!(s.set(1, b"b", &[2; 10], Cond::Always), Ok(true));
    assert_eq!(s.used(), 2 * cost);
    assert_eq!(s.set(1, b"c", &[3; 10], Cond::Always), Err(KvError::Oom));
    assert_eq!(s.set(1, b"c", b"", Cond::Always), Err(KvError::Oom), "a new key always grows");
    // One byte more than the value's size class holds: the next class, growth (within the class it is free).
    let grow = heap::footprint(HEADER + 10, 8) - HEADER + 1;
    assert_eq!(s.append(1, b"a", &std::vec![b'x'; grow - 10]), Err(KvError::Oom));
    assert_eq!(s.getset(1, b"a", &std::vec![9; grow]).err(), Some(KvError::Oom));
    assert_eq!(s.incr_by(1, b"c", 1), Err(KvError::Oom));
    assert_eq!(s.len(), 2);
    assert_eq!(s.get(1, b"a").map(Value::as_slice), Some(&[1u8; 10][..]), "unchanged");
    // Same size or smaller: allowed at the cap.
    assert_eq!(s.set(1, b"a", &[7; 10], Cond::Always), Ok(true));
    assert_eq!(s.set(1, b"a", b"1", Cond::Always), Ok(true));
    assert!(s.used() <= 2 * cost);
    // INCR of a unique counter in place does not grow.
    assert_eq!(s.incr_by(1, b"a", 1), Ok(2));
    // NX on an existing key writes nothing: not refused.
    assert_eq!(s.set(1, b"b", &[0; 100], Cond::Nx), Ok(false));
    assert!(s.del(1, b"b"));
    assert_eq!(s.set(1, b"c", &[3; 10], Cond::Always), Ok(true));
    assert_eq!(s.used(), s.charged());
    assert!(s.used() <= s.cap());
    // Lowering the cap keeps the data; only growth is refused.
    s.set_cap(0);
    assert_eq!(s.len(), 2);
    assert_eq!(s.set(1, b"c", b"1", Cond::Always), Ok(true));
    assert_eq!(s.set(1, b"d", b"1", Cond::Always), Err(KvError::Oom));
    assert!(s.del(1, b"c"));
}

#[test]
fn integers_format_like_redis() {
    let mut b = [0u8; 20];
    for v in [0i64, 1, -1, 10, i64::MAX, i64::MIN, 1234567890] {
        assert_eq!(format_i64(v, &mut b), std::format!("{v}").as_bytes());
    }
}

/// Allocations are charged as the kernel heap rounds them, so the cap bounds real memory: a small one as its size
/// class, a large one as its power-of-two page run (a value just over a power of two costs the next one).
#[test]
fn large_allocations_are_charged_as_buddy_blocks() {
    assert_eq!(heap_cost(0), 0, "an empty key allocates nothing");
    assert_eq!(heap_cost(1), 16);
    assert_eq!(heap_cost(129), 160);
    assert_eq!(heap_cost(heap::SMALL_MAX), heap::SMALL_MAX);
    assert_eq!(heap_cost(heap::SMALL_MAX + 1), 128 << 10);
    assert_eq!(heap_cost((32 << 10) + 1), 40 << 10, "33 KiB: the 40 KiB class");
    assert_eq!(heap_cost(4 << 20), 4 << 20);
    assert_eq!(heap_cost((4 << 20) + 1), 8 << 20);
    assert_eq!(heap_cost(usize::MAX), usize::MAX);
    // Under miri every class boundary and its neighbours only (the exhaustive loop takes minutes there).
    let sizes: Vec<usize> = if cfg!(miri) {
        heap::CLASS_SIZES.iter().flat_map(|&c| [c - 1, c, c + 1]).filter(|&n| n <= heap::SMALL_MAX).collect()
    } else {
        (1..=heap::SMALL_MAX).collect()
    };
    for n in sizes {
        let cost = heap_cost(n);
        assert!(cost >= n && heap::CLASS_SIZES.contains(&cost), "{n} bytes charged {cost}");
    }
    let big = (1 << 20) - HEADER + 1;
    assert_eq!(entry_cost(3, Value::footprint_of(big)), ENTRY_OVERHEAD + 16 + (2 << 20));
    // Two such values do not fit a 3 MiB cap, though their bytes would.
    let mut s = Store::new(3 << 20);
    assert_eq!(s.set(1, b"a", &std::vec![0; big], Cond::Always), Ok(true));
    assert_eq!(s.used(), entry_cost(1, Value::footprint_of(big)));
    assert_eq!(s.set(2, b"b", &std::vec![0; big], Cond::Always), Err(KvError::Oom));
    // An APPEND that crosses into a larger block is charged that block.
    assert_eq!(s.append(1, b"a", &std::vec![0; 1 << 20]), Err(KvError::Oom));
    assert_eq!(s.used(), s.charged());
}

/// The logged APPEND's two halves: `append_in_place` only when unique with room (never allocates, never fails
/// otherwise); `try_concat` builds a new value and leaves the old one (and a loan of it) as they were.
#[test]
fn append_in_place_and_concat() {
    let mut v = Value::try_from_slice(b"abc").unwrap();
    let room = v.capacity() - v.len();
    assert!(!v.append_in_place(&alloc::vec![b'x'; room + 1]), "no room: refused");
    assert_eq!(v.as_slice(), b"abc");
    if room > 0 {
        assert!(v.append_in_place(b"d"));
        assert_eq!(v.as_slice(), b"abcd");
    }
    let loan = v.lend();
    assert!(!v.append_in_place(b""), "lent: refused");
    let w = v.try_concat(b"-tail").unwrap();
    assert_eq!(w.as_slice(), [v.as_slice(), b"-tail"].concat());
    assert!(w.capacity() >= w.len() && w.loans() == 0);
    assert_eq!(loan.as_slice(), v.as_slice(), "the loan still reads the old bytes");
    loan.release();
    // Concatenating grows like `try_append` (at least doubling), so repeated appends stay amortized.
    let mut c = Value::try_from_slice(&[7u8; 100]).unwrap();
    for _ in 0..20 {
        c = c.try_concat(&[1u8; 10]).unwrap();
    }
    assert_eq!(c.len(), 300);
    assert!(c.capacity() >= 300);
}

/// Every way to change a key's value keeps its expiry (in place, copied while lent, grown), and a fresh value has none.
#[test]
fn an_expiry_survives_every_change_of_the_value() {
    let fresh = || {
        let mut v = Value::try_from_slice(b"12").unwrap();
        assert_eq!(v.expiry(), 0);
        assert!(!v.is_expired(u64::MAX), "0 is no expiry");
        v.set_expiry(77);
        v
    };
    for lent in [false, true] {
        for len in [1usize, 100] {
            type Change = fn(&mut Value, &[u8]);
            let changes: [(&str, Change); 3] = [
                ("append", |v, d| v.try_append(d).unwrap()),
                ("assign", |v, d| v.try_assign(d).unwrap()),
                ("concat", |v, d| *v = v.try_concat(d).unwrap()),
            ];
            for (what, change) in changes {
                let mut v = fresh();
                let loan = lent.then(|| v.lend());
                change(&mut v, &std::vec![b'0'; len]);
                assert_eq!(v.expiry(), 77, "{what}, {len} bytes, lent: {lent}");
                if let Some(loan) = loan {
                    assert_eq!(loan.as_slice(), b"12");
                    loan.release();
                }
            }
        }
    }
    let mut v = fresh();
    assert!(v.append_in_place(b"3"));
    assert_eq!((v.as_slice(), v.expiry()), (&b"123"[..], 77));
    assert!(!v.is_expired(76) && v.is_expired(77) && v.is_expired(78));
    v.set_expiry(u64::MAX);
    assert!(!v.is_expired(u64::MAX - 1) && v.is_expired(u64::MAX));
    assert_eq!(Value::try_concat_slices(b"a", b"b").unwrap().expiry(), 0);
}

/// The expiry changes while the value is lent, from the loan's point of view (miri: no reference is invalidated).
#[test]
fn set_expiry_while_lent() {
    let mut v = Value::try_from_slice(b"hello").unwrap();
    let loan = v.lend();
    let bytes = loan.as_slice();
    for e in [5, 0, 9] {
        v.set_expiry(e);
        assert_eq!((v.expiry(), bytes, v.loans()), (e, &b"hello"[..], 1));
    }
    loan.release();
    assert_eq!((v.expiry(), v.as_slice()), (9, &b"hello"[..]));
}

/// Capacities that do not fit the header's `u32` are refused before anything is allocated, and the predicted
/// footprints say so.
#[test]
#[cfg(target_pointer_width = "64")]
fn no_value_past_u32_capacity() {
    use super::value::MAX_CAP;
    for cap in [MAX_CAP + 1, 1 << 40, usize::MAX - HEADER, usize::MAX] {
        assert!(Value::with_capacity(cap).is_err(), "{cap}");
        assert_eq!(Value::footprint_of(cap), usize::MAX, "{cap}");
    }
    assert_eq!(Value::footprint_of(MAX_CAP), HEADER + MAX_CAP);
    let v = Value::try_from_slice(b"12345").unwrap();
    assert_eq!(v.footprint_after_append(MAX_CAP - 5), Ok(HEADER + MAX_CAP));
    assert!(v.footprint_after_append(MAX_CAP - 4).is_err());
    assert_eq!(v.footprint_after_assign(MAX_CAP), HEADER + MAX_CAP);
    assert_eq!(v.footprint_after_assign(MAX_CAP + 1), usize::MAX);
    // Growth doubles up to the limit, and fails past it, not before.
    assert_eq!(super::value::grown(MAX_CAP / 2 + 2, MAX_CAP / 2 + 1), Ok(MAX_CAP));
    assert_eq!(super::value::grown(MAX_CAP, MAX_CAP - 1), Ok(MAX_CAP));
    assert!(super::value::grown(MAX_CAP + 1, MAX_CAP).is_err());
    assert_eq!(super::value::grown(9, 8), Ok(16));
    assert_eq!(super::value::grown(1, 0), Ok(8));
    // A store refuses one by its cap, whatever that is.
    assert!(entry_cost(3, Value::footprint_of(MAX_CAP + 1)) == usize::MAX);
}
