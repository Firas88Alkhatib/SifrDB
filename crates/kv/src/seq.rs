//! [`Sequencer`]: the per-key order of a core's commands while some of them wait for a table read (roadmap 7.3b-i).
//!
//! A command whose key is in no memtable may need a read of the tables before it can run ([`exec`](crate::exec)),
//! and that read is asynchronous. Meanwhile later commands on the same key, from any connection, must not overtake
//! it, while commands on other keys go on. The sequencer tracks the commands that hold keys (*active*: running, or
//! waiting for their read) and the ones queued behind them (*waiting*), in arrival order, by key hash.
//!
//! **Guarantee.** A command runs only when no earlier-arrived command that is still active or waiting shares a key
//! with it ([`Keys`]). So the commands on any one key run in arrival order, one at a time, and a command over several
//! keys runs at one point in that order on all of them: the results equal those of running every command alone in
//! arrival order (proptested against that model). Key hashes stand in for keys: two keys with one hash only wait for
//! each other needlessly. Every key of a command is tracked, however many (a multi-key write's part holds all of its
//! keys, roadmap 8.1a): each slot keeps its keys sorted and without repeats, in room kept for [`INLINE_KEYS`] and
//! grown (fallibly) for more; room past [`KEEP_KEYS`] is given back when the slot frees. A command over all keys
//! (FLUSHALL, the start of a merge scan) is a *barrier*: it waits for every earlier command and every later one waits
//! for it. A command whose keys find no memory to be stored is taken as a barrier too (correct, only slower).
//!
//! **Holds.** Nothing here ends a command but [`finish`](Sequencer::finish) or [`cancel`](Sequencer::cancel): a
//! caller may keep a command's keys after its request was answered (a part of a multi-key write, held until the
//! write's release, ADR 0012); to the sequencer that is a command still running.
//!
//! **What the kernel must do.** Submit a core's commands in arrival order: for one connection that is its order
//! (the server already keeps one connection's requests to one core in order). Reply in each connection's order: the
//! sequencer may run a connection's later command on another key before an earlier one waiting for its read (no
//! client can tell: that earlier command's key is held from its arrival, so it sees what it would have seen at once),
//! so the server's in-order reply queue per connection is what keeps replies in order. A scan holds its barrier only
//! until it has begun (it sees the memtables as they were then), not while it reads the tables.
//!
//! **Bounds.** A fixed number of slots allocated once ([`Sequencer::new`]); no allocation per command of up to
//! [`INLINE_KEYS`] keys (a wider one may grow its slot's room, or the sort buffer's, once). The lookups visit the slots
//! in use only (taken lowest first, so they stay at the front). When every
//! slot is taken, [`Full`]: back-pressure (the command stays unexecuted, like the log's `Busy`). While no command is
//! active or waiting ([`is_idle`](Sequencer::is_idle)) the caller runs commands directly, with no lookup here.

use alloc::vec::Vec;

/// Keys a slot (and the sort buffer) has room for from the start: commands with up to this many never allocate.
pub const INLINE_KEYS: usize = 4;
/// A slot whose room grew past this many keys gives it back when it frees.
pub const KEEP_KEYS: usize = 64;

/// The keys of a command, by hash.
#[derive(Clone, Copy, Debug)]
pub enum Keys<'a> {
    One(u64),
    /// Any number, in any order, repeats allowed: every one is tracked.
    Many(&'a [u64]),
    /// Every key (a barrier).
    All,
}

/// Every slot is taken: try the command again once one is released ([`Sequencer::finish`]). Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

/// A command registered in the sequencer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    slot: u32,
    seq: u64,
}

/// What [`Sequencer::admit`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// No earlier command holds its keys: run it now. Not registered: if it needs a read, [`hold`](Sequencer::hold)
    /// its keys before anything else is admitted.
    Run,
    /// Queued behind an earlier command: it comes out of [`next_ready`](Sequencer::next_ready).
    Wait(Ticket),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Free,
    Waiting,
    Active,
}

#[derive(Debug)]
struct Slot<T> {
    state: State,
    /// Arrival number.
    seq: u64,
    /// A barrier (every key).
    all: bool,
    /// Its keys, sorted, without repeats (unused for a barrier).
    keys: Vec<u64>,
    item: Option<T>,
}

impl<T> Slot<T> {
    fn keys(&self) -> Option<&[u64]> {
        (!self.all).then_some(&self.keys[..])
    }
}

/// Whether two commands' keys overlap (`None`: a barrier). Both sorted.
#[inline]
fn overlap(a: Option<&[u64]>, b: Option<&[u64]>) -> bool {
    let (Some(a), Some(b)) = (a, b) else { return true };
    match (a, b) {
        ([], _) | (_, []) => false,
        ([k], other) | (other, [k]) => other.binary_search(k).is_ok(),
        _ => {
            let (mut i, mut j) = (0, 0);
            while i < a.len() && j < b.len() {
                match a[i].cmp(&b[j]) {
                    core::cmp::Ordering::Less => i += 1,
                    core::cmp::Ordering::Greater => j += 1,
                    core::cmp::Ordering::Equal => return true,
                }
            }
            false
        }
    }
}

/// `keys` sorted without repeats into `buf`: `None` for a barrier (every key, or no memory to hold them).
fn sorted<'b>(keys: Keys<'_>, buf: &'b mut Vec<u64>) -> Option<&'b [u64]> {
    buf.clear();
    match keys {
        Keys::All => return None,
        Keys::One(h) => {
            buf.try_reserve(1).ok()?;
            buf.push(h);
        }
        Keys::Many(hs) => {
            buf.try_reserve(hs.len()).ok()?;
            buf.extend_from_slice(hs);
            buf.sort_unstable();
            buf.dedup();
        }
    }
    Some(&buf[..])
}

/// The per-key order of one core's commands (module docs). `T`: what the caller needs to run a queued command (a
/// request's slot, its connection).
pub struct Sequencer<T> {
    slots: Vec<Slot<T>>,
    /// Slots not free.
    used: usize,
    next_seq: u64,
    /// The arriving command's keys, sorted (reused).
    scratch: Vec<u64>,
    /// Slots waiting.
    waiting: usize,
    /// The keys released (finished or cancelled) since `next_ready` last returned `None`, while commands waited:
    /// only waiting commands that share one of them can have become ready (`released_all`: any of them, after a
    /// barrier, or when the list would grow past [`RELEASED_MAX`] or found no memory). `released_sorted`: sorted
    /// and without repeats.
    released: Vec<u64>,
    /// Something was released (a waiting barrier may have become ready, even after a command with no keys).
    released_any: bool,
    released_all: bool,
    released_sorted: bool,
}

/// Released keys kept for `next_ready` before it rechecks every waiting command instead.
const RELEASED_MAX: usize = 4 * KEEP_KEYS;

/// Whether a command with keys `mine` (sorted; `None`: a barrier) overlaps one in use among `slots` (`used` of them).
fn any_overlap<T>(slots: &[Slot<T>], used: usize, mine: Option<&[u64]>) -> bool {
    let mut seen = 0;
    for s in slots {
        if seen == used {
            break;
        }
        if s.state == State::Free {
            continue;
        }
        seen += 1;
        if overlap(mine, s.keys()) {
            return true;
        }
    }
    false
}

impl<T: Copy> Sequencer<T> {
    /// A sequencer of `capacity` slots (at most `u32::MAX`), allocated here once. `None`: no memory.
    pub fn new(capacity: usize) -> Option<Self> {
        let capacity = capacity.min(u32::MAX as usize);
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity).ok()?;
        for _ in 0..capacity {
            let mut keys = Vec::new();
            keys.try_reserve_exact(INLINE_KEYS).ok()?;
            slots.push(Slot { state: State::Free, seq: 0, all: false, keys, item: None });
        }
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(INLINE_KEYS).ok()?;
        let mut released = Vec::new();
        released.try_reserve_exact(INLINE_KEYS).ok()?;
        Some(Sequencer {
            slots,
            used: 0,
            next_seq: 0,
            scratch,
            waiting: 0,
            released,
            released_any: false,
            released_all: false,
            released_sorted: true,
        })
    }

    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Commands active or waiting.
    pub fn len(&self) -> usize {
        self.used
    }

    /// Whether no command is active or waiting: every command may run at once (the hot path: no lookup).
    #[inline]
    pub fn is_idle(&self) -> bool {
        self.used == 0
    }

    /// [`is_idle`](Self::is_idle).
    pub fn is_empty(&self) -> bool {
        self.is_idle()
    }

    /// Whether a command arriving now with `keys` must wait (an active or waiting command shares a key).
    pub fn conflicts(&mut self, keys: Keys<'_>) -> bool {
        if self.used == 0 {
            return false;
        }
        let mine = sorted(keys, &mut self.scratch);
        any_overlap(&self.slots, self.used, mine)
    }

    fn take(&mut self, state: State, keys: Keys<'_>, item: T) -> Result<Ticket, Full> {
        let slot = self.slots.iter().position(|s| s.state == State::Free).ok_or(Full)?;
        let seq = self.next_seq;
        self.next_seq += 1;
        let mine = sorted(keys, &mut self.scratch);
        let s = &mut self.slots[slot];
        s.keys.clear();
        s.all = match mine {
            Some(ks) if s.keys.try_reserve(ks.len()).is_ok() => {
                s.keys.extend_from_slice(ks);
                false
            }
            // Every key, or no memory to keep them: a barrier.
            _ => true,
        };
        s.state = state;
        s.seq = seq;
        s.item = Some(item);
        self.used += 1;
        if state == State::Waiting {
            self.waiting += 1;
        }
        Ok(Ticket { slot: slot as u32, seq })
    }

    /// Frees slot `i` (its room past [`KEEP_KEYS`] given back), noting its keys for `next_ready` while commands
    /// wait.
    fn free(&mut self, i: usize) {
        let s = &mut self.slots[i];
        if s.state == State::Waiting {
            self.waiting -= 1;
        }
        if self.waiting > 0 {
            self.released_any = true;
        }
        if self.waiting > 0 && !self.released_all {
            match s.keys() {
                Some(ks)
                    if self.released.len() + ks.len() <= RELEASED_MAX
                        && self.released.try_reserve(ks.len()).is_ok() =>
                {
                    self.released.extend_from_slice(ks);
                    self.released_sorted = false;
                }
                _ => {
                    self.released_all = true;
                    self.released.clear();
                }
            }
        }
        s.state = State::Free;
        s.item = None;
        if s.keys.capacity() > KEEP_KEYS {
            s.keys = Vec::new();
        }
        self.used -= 1;
    }

    /// A command arrives: [`Admit::Run`] if nothing earlier holds its keys, else it is queued ([`Admit::Wait`]);
    /// [`Full`] if it must be queued and no slot is free.
    pub fn admit(&mut self, keys: Keys<'_>, item: T) -> Result<Admit, Full> {
        if !self.conflicts(keys) {
            return Ok(Admit::Run);
        }
        self.take(State::Waiting, keys, item).map(Admit::Wait)
    }

    /// A command that was admitted to run (and nothing was admitted since) needs a read, or keeps its keys past its
    /// answer (a hold): it holds its keys until [`finish`](Self::finish). [`Full`]: no slot (it must not run yet:
    /// nothing it did may be kept; retry it later).
    pub fn hold(&mut self, keys: Keys<'_>, item: T) -> Result<Ticket, Full> {
        debug_assert!(!self.conflicts(keys), "kv: a held command shares a key with an earlier one");
        self.take(State::Active, keys, item)
    }

    /// Whether `t` names a command still registered.
    fn live(&self, t: Ticket) -> Option<usize> {
        let s = self.slots.get(t.slot as usize)?;
        (s.state != State::Free && s.seq == t.seq).then_some(t.slot as usize)
    }

    /// The command of `t` is done: its keys are released. Commands it held up come out of
    /// [`next_ready`](Self::next_ready). A stale ticket is ignored.
    pub fn finish(&mut self, t: Ticket) {
        if let Some(i) = self.live(t) {
            debug_assert_eq!(self.slots[i].state, State::Active, "kv: a waiting command finished");
            self.free(i);
        }
    }

    /// Withdraws the command of `t`, waiting or active (a caller that registered it and then could not keep it, e.g.
    /// no memory to hold its arguments): as if it never arrived. A stale ticket is ignored.
    pub fn cancel(&mut self, t: Ticket) {
        if let Some(i) = self.live(t) {
            self.free(i);
        }
    }

    /// The earliest waiting command that may run now (no earlier active or waiting command shares a key): it becomes
    /// active, holding its keys until [`finish`](Self::finish). Call until `None` after each `finish` (or `cancel`).
    ///
    /// Cost: only waiting commands that share a key released since the last `None` are candidates (a command that
    /// waited behind none of them is still blocked), each checked against the commands in use: O(candidates x used x
    /// keys) per call, O(used) when nothing waits.
    pub fn next_ready(&mut self) -> Option<(Ticket, T)> {
        if self.waiting == 0 || !self.released_any {
            self.clear_released();
            return None;
        }
        if !self.released_sorted {
            self.released.sort_unstable();
            self.released.dedup();
            self.released_sorted = true;
        }
        let released = (!self.released_all).then_some(&self.released[..]);
        let mut best: Option<usize> = None;
        let mut seen = 0;
        for (i, w) in self.slots.iter().enumerate() {
            if seen == self.used {
                break;
            }
            if w.state == State::Free {
                continue;
            }
            seen += 1;
            if w.state != State::Waiting
                || best.is_some_and(|b| self.slots[b].seq < w.seq)
                || !overlap(w.keys(), released)
            {
                continue;
            }
            let mut in_use = self.slots.iter().filter(|u| u.state != State::Free).take(self.used);
            let blocked = in_use.any(|u| u.seq < w.seq && overlap(w.keys(), u.keys()));
            if !blocked {
                best = Some(i);
            }
        }
        let Some(i) = best else {
            self.clear_released();
            return None;
        };
        self.waiting -= 1;
        let s = &mut self.slots[i];
        s.state = State::Active;
        Some((Ticket { slot: i as u32, seq: s.seq }, s.item?))
    }

    /// Nothing more can have become ready: the released keys are forgotten (room past [`KEEP_KEYS`] given back).
    fn clear_released(&mut self) {
        self.released.clear();
        self.released_any = false;
        self.released_all = false;
        self.released_sorted = true;
        if self.released.capacity() > KEEP_KEYS {
            self.released = Vec::new();
        }
    }
}
