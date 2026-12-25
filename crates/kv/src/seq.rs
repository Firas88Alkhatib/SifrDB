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
//! each other needlessly. A command with more than [`INLINE_KEYS`] keys, and a command over all keys (FLUSHALL, the
//! start of a merge scan), is a *barrier*: it waits for every earlier command and every later one waits for it.
//!
//! **What the kernel must do.** Submit a core's commands in arrival order: for one connection that is its order
//! (the server already keeps one connection's requests to one core in order). Reply in each connection's order: the
//! sequencer may run a connection's later command on another key before an earlier one waiting for its read (no
//! client can tell: that earlier command's key is held from its arrival, so it sees what it would have seen at once),
//! so the server's in-order reply queue per connection is what keeps replies in order. A scan holds its barrier only
//! until it has begun (it sees the memtables as they were then), not while it reads the tables.
//!
//! **Bounds.** A fixed number of slots allocated once ([`Sequencer::new`]); no allocation per command. When every
//! slot is taken, [`Full`]: back-pressure (the command stays unexecuted, like the log's `Busy`). While no command is
//! active or waiting ([`is_idle`](Sequencer::is_idle)) the caller runs commands directly, with no lookup here.

use alloc::vec::Vec;

/// Keys a command may hold without being a barrier.
pub const INLINE_KEYS: usize = 4;

/// The keys of a command, by hash.
#[derive(Clone, Copy, Debug)]
pub enum Keys<'a> {
    One(u64),
    /// Up to [`INLINE_KEYS`] are tracked; more make the command a barrier.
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

/// `n` of a barrier.
const BARRIER: u8 = u8::MAX;

#[derive(Clone, Copy, Debug)]
struct Slot<T> {
    state: State,
    /// Arrival number.
    seq: u64,
    /// Keys in `keys`, or `BARRIER`.
    n: u8,
    keys: [u64; INLINE_KEYS],
    item: Option<T>,
}

impl<T> Slot<T> {
    fn keys(&self) -> Option<&[u64]> {
        (self.n != BARRIER).then(|| &self.keys[..usize::from(self.n)])
    }
}

/// Whether two commands' keys overlap (`None`: a barrier).
#[inline]
fn overlap(a: Option<&[u64]>, b: Option<&[u64]>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.iter().any(|k| b.contains(k)),
        _ => true,
    }
}

/// A command's keys as stored: up to [`INLINE_KEYS`], else a barrier.
fn stored(keys: Keys<'_>) -> (u8, [u64; INLINE_KEYS]) {
    let mut out = [0; INLINE_KEYS];
    match keys {
        Keys::One(h) => {
            out[0] = h;
            (1, out)
        }
        Keys::Many(hs) if hs.len() <= INLINE_KEYS => {
            out[..hs.len()].copy_from_slice(hs);
            (hs.len() as u8, out)
        }
        Keys::Many(_) | Keys::All => (BARRIER, out),
    }
}

/// The per-key order of one core's commands (module docs). `T`: what the caller needs to run a queued command (a
/// request's slot, its connection).
pub struct Sequencer<T> {
    slots: Vec<Slot<T>>,
    /// Slots not free.
    used: usize,
    next_seq: u64,
}

impl<T: Copy> Sequencer<T> {
    /// A sequencer of `capacity` slots (at most `u32::MAX`), allocated here once. `None`: no memory.
    pub fn new(capacity: usize) -> Option<Self> {
        let capacity = capacity.min(u32::MAX as usize);
        let mut slots = Vec::new();
        slots.try_reserve_exact(capacity).ok()?;
        slots.resize(capacity, Slot { state: State::Free, seq: 0, n: 0, keys: [0; INLINE_KEYS], item: None });
        Some(Sequencer { slots, used: 0, next_seq: 0 })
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
    pub fn conflicts(&self, keys: Keys<'_>) -> bool {
        if self.used == 0 {
            return false;
        }
        let (n, ks) = stored(keys);
        let mine = (n != BARRIER).then(|| &ks[..usize::from(n)]);
        self.slots.iter().any(|s| s.state != State::Free && overlap(mine, s.keys()))
    }

    fn take(&mut self, state: State, keys: Keys<'_>, item: T) -> Result<Ticket, Full> {
        let slot = self.slots.iter().position(|s| s.state == State::Free).ok_or(Full)?;
        let (n, ks) = stored(keys);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.slots[slot] = Slot { state, seq, n, keys: ks, item: Some(item) };
        self.used += 1;
        Ok(Ticket { slot: slot as u32, seq })
    }

    /// A command arrives: [`Admit::Run`] if nothing earlier holds its keys, else it is queued ([`Admit::Wait`]);
    /// [`Full`] if it must be queued and no slot is free.
    pub fn admit(&mut self, keys: Keys<'_>, item: T) -> Result<Admit, Full> {
        if !self.conflicts(keys) {
            return Ok(Admit::Run);
        }
        self.take(State::Waiting, keys, item).map(Admit::Wait)
    }

    /// A command that was admitted to run (and nothing was admitted since) needs a read: it holds its keys until
    /// [`finish`](Self::finish). [`Full`]: no slot (it must not run yet: nothing it did may be kept; retry it later).
    pub fn hold(&mut self, keys: Keys<'_>, item: T) -> Result<Ticket, Full> {
        debug_assert!(!self.conflicts(keys), "kv: a held command shares a key with an earlier one");
        self.take(State::Active, keys, item)
    }

    /// The command of `t` is done: its keys are released. Commands it held up come out of
    /// [`next_ready`](Self::next_ready). A stale ticket is ignored.
    pub fn finish(&mut self, t: Ticket) {
        if let Some(s) = self.slots.get_mut(t.slot as usize)
            && s.state != State::Free
            && s.seq == t.seq
        {
            debug_assert_eq!(s.state, State::Active, "kv: a waiting command finished");
            s.state = State::Free;
            s.item = None;
            self.used -= 1;
        }
    }

    /// Withdraws the command of `t`, waiting or active (a caller that registered it and then could not keep it, e.g.
    /// no memory to hold its arguments): as if it never arrived. A stale ticket is ignored.
    pub fn cancel(&mut self, t: Ticket) {
        if let Some(s) = self.slots.get_mut(t.slot as usize)
            && s.state != State::Free
            && s.seq == t.seq
        {
            s.state = State::Free;
            s.item = None;
            self.used -= 1;
        }
    }

    /// The earliest waiting command that may run now (no earlier active or waiting command shares a key): it becomes
    /// active, holding its keys until [`finish`](Self::finish). Call until `None` after each `finish`.
    pub fn next_ready(&mut self) -> Option<(Ticket, T)> {
        let mut best: Option<usize> = None;
        for (i, w) in self.slots.iter().enumerate() {
            if w.state != State::Waiting || best.is_some_and(|b| self.slots[b].seq < w.seq) {
                continue;
            }
            let blocked =
                self.slots.iter().any(|u| u.state != State::Free && u.seq < w.seq && overlap(w.keys(), u.keys()));
            if !blocked {
                best = Some(i);
            }
        }
        let i = best?;
        let s = &mut self.slots[i];
        s.state = State::Active;
        Some((Ticket { slot: i as u32, seq: s.seq }, s.item?))
    }
}
