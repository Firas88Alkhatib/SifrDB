//! [`Memtables`]: a core's memtables of the LSM engine (roadmap 7.3b-i, ADR 0010): the active [`Store`] that takes
//! the writes and up to [`MAX_FROZEN`] frozen ones before it, read-only, which keep answering reads until their tables
//! are in ([`Memtables::flushed`]). Below them lie the tables (`crates/lsm`), which the caller reads when a command
//! needs a key no store has ([`exec`](crate::exec)).
//!
//! **Older data.** Once older data may exist (a freeze happened, or recovery found tables: [`Memtables::set_tables`]),
//! deletes leave tombstones and a miss in every store is not an answer. Before that the active store is a plain hash
//! store, as fast as before: a miss means absent.
//!
//! **Freeze and flush.** [`Memtables::freeze`] moves the active store behind an `Rc` and starts an empty active store.
//! Frozen stores are flushed oldest first (the flush task holds a clone of [`Memtables::to_flush`] and sorts it in
//! bounded steps: [`Store::flush_order`], [`FlushOrder`]). Values lent from a frozen store stay valid after it is
//! dropped: a loan holds its value's bytes (`value` module). Each store has the active store's cap: memory holds at
//! most `1 + MAX_FROZEN` caps of entries.
//!
//! **Expiry** (ADR 0013). An expired value reads as absent and hides older copies like a tombstone. A log record still
//! needed may be relative to it, though, so a flush or a compaction may drop it only while no (newer) memtable has an
//! entry for its key: [`Memtables::to_table`] decides for the store being flushed (the oldest frozen one, and only
//! that one), [`Memtables::has_entry`] is the compaction's question (`lsm::ExpiryRule::may_drop`).
//!
//! **Merge scans** ([`scan`](crate::scan)) freeze the active store when they begin (if it has entries), so a scan
//! reads only immutable stores, which it holds (`Rc`) until it ends, and the tables of its `lsm::Version`. Nothing in
//! the stores or here tracks open scans.

use alloc::{rc::Rc, vec::Vec};
use core::cmp::Ordering;

use lsm::{Checkpoint, FlushPlan, Lookup, StepSort};

use crate::{
    Entry, Found, KvError, Older, Store,
    redo::{self, Redo, ReplayError, TableRead},
};

/// The most frozen stores at once: a freeze (or a scan's begin) beyond it waits for a flush.
pub const MAX_FROZEN: usize = 4;

/// Why a freeze was refused. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreezeError {
    /// [`MAX_FROZEN`] stores are still being flushed.
    Busy,
    /// No memory for the list of frozen stores.
    Oom,
}

/// The active store and the frozen ones (module docs).
pub struct Memtables {
    pub(crate) active: Store,
    /// Oldest first (the next to flush).
    pub(crate) frozen: Vec<Rc<Store>>,
    /// Older data may exist below the active store (tables, or a frozen store).
    pub(crate) older: bool,
    /// A FLUSHALL ran while older data existed: the caller must drop the tables (`take_tables_dropped`).
    tables_dropped: bool,
    /// Caps of records replay may hold (`set_replay_stores`).
    replay_stores: usize,
}

impl Memtables {
    /// Memtables with an empty active store of cap `cap` and nothing below it.
    pub fn new(cap: usize) -> Memtables {
        Memtables { active: Store::new(cap), frozen: Vec::new(), older: false, tables_dropped: false, replay_stores: 1 }
    }

    pub fn active(&self) -> &Store {
        &self.active
    }

    /// The active store, for direct use (tests; the cap). Writes through it bypass [`exec`](crate::exec)'s rules for
    /// older data.
    pub fn active_mut(&mut self) -> &mut Store {
        &mut self.active
    }

    /// The frozen stores, oldest first.
    pub fn frozen(&self) -> &[Rc<Store>] {
        &self.frozen
    }

    /// The frozen store to flush next (the oldest).
    pub fn to_flush(&self) -> Option<&Rc<Store>> {
        self.frozen.first()
    }

    /// Whether older data may exist below the active store (module docs).
    pub fn has_older(&self) -> bool {
        self.older
    }

    /// Whether the tables may hold data (recovery found tables): deletes leave tombstones from now on. `false` only
    /// for tables that hold nothing (it does not clear tombstones already stored); a frozen store keeps it on.
    pub fn set_tables(&mut self, on: bool) {
        self.older = on || !self.frozen.is_empty();
        self.active.set_tombstones(self.older);
    }

    /// Keys in memory, expired ones included, when nothing lies below (DBSIZE without a scan); `None` when older data
    /// may exist.
    pub fn len_in_memory(&self) -> Option<usize> {
        (!self.older).then(|| self.active.len())
    }

    /// Freezes the active store (module docs): the frozen store, for the flush (it is also [`to_flush`] if no older
    /// one waits). Refused while [`MAX_FROZEN`] are frozen. From now on older data exists. Allocates one `Rc`, which
    /// cannot report failure (`Rc::try_new` is unstable): a small, rare allocation; an out-of-memory heap panics here.
    ///
    /// [`to_flush`]: Self::to_flush
    pub fn freeze(&mut self) -> Result<Rc<Store>, FreezeError> {
        if self.frozen.len() >= MAX_FROZEN {
            return Err(FreezeError::Busy);
        }
        self.frozen.try_reserve(1).map_err(|_| FreezeError::Oom)?;
        let mut fresh = Store::new(self.active.cap());
        fresh.set_tombstones(true);
        let frozen = Rc::new(core::mem::replace(&mut self.active, fresh));
        self.frozen.push(frozen.clone());
        self.older = true;
        Ok(frozen)
    }

    /// The oldest frozen store's table is in the current `lsm::Version` (its flush committed): drops it (scans that
    /// began before keep their clones).
    pub fn flushed(&mut self) {
        debug_assert!(!self.frozen.is_empty(), "kv: flushed without a frozen store");
        if !self.frozen.is_empty() {
            self.frozen.remove(0);
        }
    }

    /// FLUSHALL: empties the active store and drops the frozen ones (scans and flushes hold their own clones).
    /// Cannot fail, so a logged FLUSHALL is always applied. With older data below, the caller must also drop the
    /// tables ([`take_tables_dropped`](Self::take_tables_dropped)), and from then on nothing older exists.
    pub fn flush_all(&mut self) {
        self.active.flush();
        self.frozen.clear();
        self.tables_dropped |= self.older;
        self.older = false;
        self.active.set_tombstones(false);
    }

    /// Whether a FLUSHALL asked for the tables to be dropped since the last call (`flush_all`).
    pub fn take_tables_dropped(&mut self) -> bool {
        core::mem::take(&mut self.tables_dropped)
    }

    /// Whether a memtable has an entry for the key, a tombstone or an expired value included: a compaction must then
    /// keep an expired copy of it (module docs, "Expiry").
    pub fn has_entry(&self, hash: u64, key: &[u8]) -> bool {
        Memtables::any_entry(&self.active, &self.frozen, hash, key)
    }

    fn any_entry(active: &Store, frozen: &[Rc<Store>], hash: u64, key: &[u8]) -> bool {
        active.find(hash, key).is_some() || frozen.iter().any(|f| f.find(hash, key).is_some())
    }

    /// What the flush of the frozen store `of` writes for its entry `e`: a tombstone for a value expired at `now`,
    /// unless a newer memtable has an entry for the key (module docs, "Expiry"); else the entry as it is. Only the
    /// oldest frozen store ([`to_flush`](Self::to_flush)) is judged, by identity: for any other store (one a FLUSHALL
    /// dropped, one already [`flushed`](Self::flushed), a newer frozen one) the stores here are not the ones newer
    /// than it, and the answer is the entry as it is, which is always right. The caller holds `of` (its `Rc`) while
    /// it flushes it, so its address names no other store meanwhile. Ask when the entry is written, with the clock
    /// the commands judge by, and not while a FLUSHALL waits for its table removal to be durable: it removed the
    /// memtable entries this rule looks for.
    pub fn to_table<'f>(&self, of: &Store, e: &FlushEntry<'f>, now: u64) -> Lookup<'f> {
        if !e.value.is_expired(now) {
            return e.value;
        }
        match self.frozen.split_first() {
            Some((oldest, newer))
                if core::ptr::eq(Rc::as_ptr(oldest), of)
                    && !Memtables::any_entry(&self.active, newer, e.hash, e.key) =>
            {
                Lookup::Deleted
            }
            _ => e.value,
        }
    }

    /// The key's state at `now` below the active store as far as memory knows: `Some` from the newest frozen store that
    /// has an entry for it, whether it expired or not, `None` if the tables must tell (or nothing lies below: then
    /// `Some(Absent)`).
    #[inline]
    pub(crate) fn below<'a>(
        frozen: &'a [Rc<Store>],
        older: bool,
        hash: u64,
        key: &[u8],
        now: u64,
    ) -> Option<Older<'a>> {
        for f in frozen.iter().rev() {
            match f.lookup_at(hash, key, now) {
                Found::Value(v) => return Some(Older::Frozen(v)),
                Found::Tombstone => return Some(Older::Absent),
                Found::Missing => {}
            }
        }
        if older { None } else { Some(Older::Absent) }
    }

    /// Applies one redo record of LSN `lsn` (`hash` gives a key's hash) at recovery. An `Append` or `Expire` whose key
    /// no store has finds its base in the tables (`tables`: `lsm::replay`'s resolver; ADR 0010): only those records are
    /// relative; INCR and the others log their result. Expiries are restored, never judged (ADR 0013). A `Del` leaves
    /// tombstones when older data exists. On an error the store may hold part of a `Del` or `SetMany` record (the
    /// caller stops replaying anyway).
    pub fn replay<T: TableRead>(
        &mut self,
        lsn: u64,
        rec: &[u8],
        hash: impl Fn(&[u8]) -> u64,
        tables: &mut T,
    ) -> Result<(), ReplayError<T::Error>> {
        // The records after the checkpoint were in the frozen stores and the active one when the core stopped, and
        // they all land in the active store now: replay allows `replay_stores` caps (`set_replay_stores`).
        let cap = self.active.cap();
        self.active.set_cap(cap.saturating_mul(self.replay_stores));
        let r = self.replay_one(lsn, rec, hash, tables);
        self.active.set_cap(cap);
        r
    }

    /// How many caps of records [`replay`](Self::replay) may put in the active store (default 1, refusing a log
    /// larger than one store, as a store that never froze must: the log then holds no more than it did). Set it to
    /// `1 + MAX_FROZEN` once stores freeze, since the log after the checkpoint may hold every frozen store's records
    /// as well as the active one's; after such a replay the active store may be over its cap (growth refused) until
    /// the caller freezes and flushes it. Records beyond that still refuse the boot (the cap shrank, or a bug):
    /// never a prefix replayed and served.
    pub fn set_replay_stores(&mut self, stores: usize) {
        self.replay_stores = stores.max(1);
    }

    fn replay_one<T: TableRead>(
        &mut self,
        lsn: u64,
        rec: &[u8],
        hash: impl Fn(&[u8]) -> u64,
        tables: &mut T,
    ) -> Result<(), ReplayError<T::Error>> {
        match redo::decode(rec).map_err(ReplayError::Decode)? {
            Redo::Set { key, value } => {
                self.active.set(hash(key), key, value, crate::Cond::Always).map_err(ReplayError::Kv)?;
            }
            Redo::Append { key, data } => {
                let h = hash(key);
                let base = Self::base(&self.active, &self.frozen, self.older, h, key, tables)?;
                self.active
                    .append_over(h, key, data, NEVER, Some(base))
                    .map_err(|e| ReplayError::Kv(crate::kv_only(e)))?;
            }
            Redo::SetEx { key, value, expiry } => {
                self.active.replay_set_ex(hash(key), key, value, expiry).map_err(ReplayError::Kv)?;
            }
            Redo::Expire { key, expiry } => {
                let h = hash(key);
                let base = Self::base(&self.active, &self.frozen, self.older, h, key, tables)?;
                self.active.replay_expire(h, key, expiry, base.bytes()).map_err(ReplayError::Kv)?;
            }
            Redo::Del(keys) => {
                for key in keys {
                    if self.older {
                        self.active.put_tombstone(hash(key), key).map_err(ReplayError::Kv)?;
                    } else {
                        self.active.del(hash(key), key);
                    }
                }
            }
            Redo::FlushAll => self.flush_all(),
            Redo::SetMany(pairs) => self.active.replay_pairs(pairs, hash).map_err(ReplayError::Kv)?,
        }
        self.active.note_lsn(lsn);
        Ok(())
    }

    /// What a relative record of `key` finds below the active store (nothing if that has an entry), not judged.
    fn base<'a, T: TableRead>(
        active: &Store,
        frozen: &'a [Rc<Store>],
        older: bool,
        hash: u64,
        key: &[u8],
        tables: &'a mut T,
    ) -> Result<Older<'a>, ReplayError<T::Error>> {
        if active.find(hash, key).is_some() {
            return Ok(Older::Absent);
        }
        Ok(match Memtables::below(frozen, older, hash, key, NEVER) {
            Some(o) => o,
            None => tables.get(key).map_err(ReplayError::Tables)?.judge(NEVER),
        })
    }
}

/// The time replay judges by: before any expiry.
const NEVER: u64 = 0;

/// An entry of a store being flushed ([`FlushOrder::entries`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushEntry<'f> {
    pub hash: u64,
    pub key: &'f [u8],
    /// The entry as the store has it ([`Memtables::to_table`] says what the table gets).
    pub value: Lookup<'f>,
}

/// A frozen store's entries in key order, for a flush: collected and sorted in bounded steps
/// ([`step`](Self::step); `lsm::StepSort`), so the core keeps serving while it sorts. Borrows the frozen store (the
/// flush task holds its `Rc`).
pub struct FlushOrder<'f> {
    store: &'f Store,
    /// Entries not collected yet.
    iter: hashbrown::hash_table::Iter<'f, Entry>,
    items: Vec<&'f Entry>,
    sort: Option<StepSort<&'f Entry>>,
    key_bytes: u64,
    value_bytes: u64,
    /// Entries with an expiry.
    expiring: u64,
}

fn by_key(a: &&Entry, b: &&Entry) -> Ordering {
    a.key.cmp(&b.key)
}

impl Store {
    /// The flush order of this (frozen) store: room for every entry is reserved here, the work is done in
    /// [`FlushOrder::step`].
    pub fn flush_order(&self) -> Result<FlushOrder<'_>, KvError> {
        let mut items = Vec::new();
        items.try_reserve_exact(self.table.len()).map_err(|_| KvError::Oom)?;
        Ok(FlushOrder {
            store: self,
            iter: self.table.iter(),
            items,
            sort: None,
            key_bytes: 0,
            value_bytes: 0,
            expiring: 0,
        })
    }
}

impl<'f> FlushOrder<'f> {
    /// Does about `budget` units of work (entries collected, or `StepSort` units); `Ok(true)` once sorted.
    pub fn step(&mut self, budget: usize) -> Result<bool, KvError> {
        if let Some(s) = &mut self.sort {
            return Ok(s.step(budget, by_key));
        }
        for e in self.iter.by_ref().take(budget.max(1)) {
            self.key_bytes += e.key.len() as u64;
            if let Some(v) = &e.value {
                self.value_bytes += v.len() as u64;
                self.expiring += u64::from(v.expiry() != 0);
            }
            // Reserved for every entry in `flush_order`: no allocation.
            self.items.push(e);
        }
        if self.items.len() == self.store.table.len() {
            // `StepSort::new` copies the pointers once (its scratch array).
            let sort = StepSort::new(core::mem::take(&mut self.items)).map_err(|_| KvError::Oom)?;
            let done = sort.is_done();
            self.sort = Some(sort);
            return Ok(done);
        }
        Ok(false)
    }

    /// The flush plan of the store (`lsm::Engine::begin_flush`), once sorted: its entries' count and sizes (upper
    /// bounds of what is written: [`Memtables::to_table`] may turn expired values into tombstones), its LSN range, and
    /// `checkpoint` (where the log is replayed from once the table is in: the caller's).
    pub fn plan(&self, checkpoint: Checkpoint) -> Option<FlushPlan> {
        self.sort.as_ref().filter(|s| s.is_done())?;
        let (min_lsn, max_lsn) = self.store.lsn_range().unwrap_or((checkpoint.lsn, checkpoint.lsn));
        Some(FlushPlan {
            entries: self.store.table.len() as u64,
            key_bytes: self.key_bytes,
            value_bytes: self.value_bytes,
            expiring: self.expiring,
            min_lsn,
            max_lsn,
            checkpoint,
        })
    }

    /// The store being flushed ([`Memtables::to_table`] takes it).
    pub fn store(&self) -> &'f Store {
        self.store
    }

    /// The entries in key order (strictly ascending: keys are unique), for `lsm::Flush::add`; `None` until sorted.
    pub fn entries(&self) -> Option<impl ExactSizeIterator<Item = FlushEntry<'f>> + '_> {
        let sorted = self.sort.as_ref()?.sorted()?;
        Some(sorted.iter().map(|e| {
            let value = match &e.value {
                Some(v) => Lookup::Value { data: v.as_slice(), expiry: v.expiry() },
                None => Lookup::Deleted,
            };
            FlushEntry { hash: e.hash, key: &e.key, value }
        }))
    }
}
