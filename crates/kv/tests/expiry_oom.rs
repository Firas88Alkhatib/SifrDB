//! Every write on a key with an expiry when the heap refuses an allocation, whichever one: `Oom`, nothing changed,
//! nothing logged, nothing left lent or leaked; and when the log refuses the record after everything was allocated. The
//! key is live, expired or deleted in the active store, or in a frozen store or a table. In a test binary of its own for
//! its allocator.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use kv::{
    KvError, Log, Memtables,
    exec::{self, Args, Error, Exec, NoTables, Op, Outcome, TableState},
    logged::NoLog,
};

thread_local! {
    /// Allocations of this thread that still succeed (`usize::MAX`: all).
    static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    /// Bytes this thread allocated and has not freed.
    static LIVE: Cell<isize> = const { Cell::new(0) };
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
        LIVE.with(|l| l.set(l.get() + layout.size() as isize));
        // SAFETY: from the caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        LIVE.with(|l| l.set(l.get() - layout.size() as isize));
        // SAFETY: from the caller: a block of `alloc`, which is `System`'s.
        unsafe { System.dealloc(p, layout) }
    }
}

#[global_allocator]
static HEAP: Failing = Failing;

/// Counts records (allocates nothing); refuses them while `full`.
struct Count {
    n: u64,
    full: bool,
}

impl Log for Count {
    type Error = ();
    fn append(&mut self, _: &[&[u8]]) -> Result<u64, ()> {
        if self.full {
            return Err(());
        }
        self.n += 1;
        Ok(self.n)
    }
}

const E: u64 = 100;
const NOW: u64 = 50;
const HASH: u64 = 1;

/// Where the key is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Active,
    /// In the active store and lent: a change of its bytes copies it.
    Lent,
    ActiveExpired,
    ActiveDeleted,
    Frozen,
    FrozenExpired,
    Table,
}

const PLACES: [Place; 7] = [
    Place::Active,
    Place::Lent,
    Place::ActiveExpired,
    Place::ActiveDeleted,
    Place::Frozen,
    Place::FrozenExpired,
    Place::Table,
];

fn setup(place: Place) -> Memtables {
    let mut mem = Memtables::new(1 << 20);
    mem.set_tables(true);
    // Three keys fill a small hash table: one more entry must grow it.
    for k in 0..3u8 {
        mem.active_mut().set(u64::from(k) + 10, &[k], b"other", kv::Cond::Always).unwrap();
    }
    let mut put = |op, expiry| {
        let args = Args::Key { hash: HASH, key: b"key", value: b"7", n: 0, expiry };
        let r = exec::execute::<NoLog>(&mut mem, None, op, args, &NoTables, 0, &mut Vec::new());
        assert!(matches!(r, Exec::Done(Outcome::Ok | Outcome::Int(1))));
    };
    match place {
        Place::Table => {}
        Place::ActiveExpired | Place::FrozenExpired => put(Op::Set, NOW),
        Place::Active | Place::Lent | Place::Frozen => put(Op::Set, E),
        Place::ActiveDeleted => {
            put(Op::Set, 0);
            put(Op::Del, 0);
        }
    }
    if matches!(place, Place::Frozen | Place::FrozenExpired) {
        mem.freeze().unwrap();
        for k in 0..3u8 {
            mem.active_mut().set(u64::from(k) + 10, &[k], b"other", kv::Cond::Always).unwrap();
        }
    }
    mem
}

type Entries = Vec<(Vec<u8>, Option<(Vec<u8>, u64, usize)>)>;

/// The active store's entries: value, expiry, loans.
fn dump(mem: &Memtables) -> (Entries, usize, Option<(u64, u64)>) {
    let s = mem.active();
    assert_eq!(s.used(), s.charged());
    assert_eq!(s.tombstones(), s.iter_all().filter(|(_, v)| v.is_none()).count());
    let mut all: Entries =
        s.iter_all().map(|(k, v)| (k.to_vec(), v.map(|v| (v.as_slice().to_vec(), v.expiry(), v.loans())))).collect();
    all.sort();
    (all, s.used(), s.lsn_range())
}

#[test]
fn a_refused_allocation_changes_nothing() {
    let big = [b'v'; 400];
    let ops: [(Op, u64, &[u8]); 15] = [
        (Op::Expire, 200, b""),
        (Op::Expire, 0, b""),
        (Op::Expire, 1, b""),
        (Op::Set, 200, &big),
        (Op::Set, 1, b"v"),
        (Op::SetNx, 200, b"v"),
        (Op::SetXx, 200, b"v"),
        (Op::GetSet, 0, b"v"),
        (Op::IncrBy, 0, b""),
        (Op::Append, 0, b"1"),
        (Op::Append, 0, &big),
        (Op::Del, 0, b""),
        (Op::DelMany, 0, b""),
        (Op::MSet, 0, &big),
        (Op::MSetNx, 0, b"v"),
    ];
    let table = TableState::Value { data: b"7", expiry: E };
    // Mentions of the key, a key only in a table, and the key again.
    let known = vec![Some(table); 3];
    // The most allocations one command made, by place.
    let mut most = [0; PLACES.len()];
    for (at, place) in PLACES.into_iter().enumerate() {
        for (op, expiry, value) in ops {
            for logged in [false, true] {
                // Miri is slow: the logged form only (it stages, and is the one with a record to lose).
                if cfg!(miri) && !logged {
                    continue;
                }
                let live = LIVE.with(Cell::get);
                let what = format!("{op:?} {expiry}, {} bytes, {place:?}, logged: {logged}", value.len());
                let mut mem = setup(place);
                let loan = (place == Place::Lent).then(|| mem.active().get(HASH, b"key").unwrap().lend());
                let before = dump(&mem);
                let mut log = Count { n: 0, full: true };
                let keys: Vec<(u64, &[u8])> = vec![(HASH, b"key"), (2, b"table"), (HASH, b"key")];
                let pairs: Vec<(u64, &[u8], &[u8])> = keys.iter().map(|&(h, k)| (h, k, value)).collect();
                let args = match op {
                    Op::DelMany => Args::Keys(&keys),
                    Op::MSet | Op::MSetNx => Args::Pairs(&pairs),
                    _ => Args::Key { hash: HASH, key: b"key", value, n: 1, expiry },
                };
                let (mut refused, mut log_refused) = (0, false);
                loop {
                    let mut scratch = Vec::new();
                    LEFT.with(|l| l.set(refused));
                    let r = match logged {
                        true => match exec::execute(&mut mem, Some(&mut log), op, args, &known, NOW, &mut scratch) {
                            Exec::Done(Outcome::Err(e)) => Err(e),
                            r => Ok(matches!(r, Exec::Done(_))),
                        },
                        false => match exec::execute::<NoLog>(&mut mem, None, op, args, &known, NOW, &mut scratch) {
                            Exec::Done(Outcome::Err(Error::Kv(e))) => Err(Error::Kv(e)),
                            r => Ok(matches!(r, Exec::Done(_))),
                        },
                    };
                    LEFT.with(|l| l.set(usize::MAX));
                    match r {
                        Ok(done) => {
                            assert!(done, "{what}: not answered");
                            break;
                        }
                        Err(Error::Kv(KvError::Oom)) => refused += 1,
                        // Everything was allocated; now with a log that takes it, and every allocation refused again.
                        Err(Error::Log(())) => {
                            assert!(!std::mem::replace(&mut log_refused, true), "{what}: refused twice");
                            log.full = false;
                            most[at] = refused.max(most[at]);
                            refused = 0;
                        }
                        Err(e) => panic!("{what}: {e:?}"),
                    }
                    assert_eq!(dump(&mem), before, "{what}: allocation {refused}, log refused: {log_refused}");
                    assert!(mem.frozen().iter().all(|f| f.iter().all(|(_, v)| v.loans() == 0)));
                    assert_eq!(log.n, 0, "{what}");
                }
                let changed = dump(&mem).0 != before.0;
                // GETSET, SET and MSET of what is there would be the only writes that leave it equal: none here is.
                assert_eq!((log.n, log_refused), (u64::from(logged && changed), logged && changed), "{what}");
                if let Some(loan) = loan {
                    assert_eq!(loan.as_slice(), b"7");
                    loan.release();
                }
                drop((mem, before, what, pairs, keys));
                assert_eq!(LIVE.with(Cell::get), live, "{op:?} {expiry} {place:?}: leaked");
            }
        }
    }
    // Over a miss in the active store: at least the value, the key and the table's growth.
    println!("{most:?}");
    assert!(most.iter().all(|&n| n >= 3), "too few allocations refused: {most:?}");
}
