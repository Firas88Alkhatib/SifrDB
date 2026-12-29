//! One device flush shared by every core's writers (ADR 0011): the group's logic without I/O.
//!
//! A *client* (in the kernel: one of a core's flushing tasks) whose writes completed needs a flush submitted after
//! they completed (NVMe: a Flush covers every command completed before its submission, on any queue). Instead of
//! submitting its own, it [`join`](FlushGroup::join)s the group:
//!
//! - no flush in flight: it becomes the *leader* of the next sequence number `s` ([`Join::Lead`]): it submits the
//!   device flush and, when it completes, calls [`complete`](FlushGroup::complete) with the result;
//! - a flush in flight: it waits for the *next* one ([`Join::Wait`]): the one in flight may have been submitted before
//!   its writes completed, so it does not count. The client then polls [`poll`](FlushGroup::poll) with its waker until
//!   it gets a [`Wake`].
//!
//! When flush `s` completes, `complete` publishes the result to every client waiting for `s` and wakes it. If clients
//! joined while `s` was in flight, flush `s + 1` is submitted at once, in the same step: one of them is woken as its
//! leader ([`Wake::Lead`]; it submits the device flush and completes it as above) and the others keep waiting for it.
//! The completing leader does not lead again itself, so its own caller is never held by other clients' flushes. A
//! client thus waits for at most two flush times, and one flush carries every client that joined before it.
//!
//! # The ordering rule
//!
//! A client's join is a read-modify-write on the group's state word, and so is every submission (a join that leads,
//! or the completion step that hands `s + 1` to a waiter). A client released by flush `t` joined while flush `t - 1`
//! was the last one submitted (or led `t` itself), so its join comes before `t`'s submission in the state word's
//! modification order: everything the client did before joining (its writes completing) happens before the leader of
//! `t` submits it. The target is stored (relaxed) in the client's slot right before the join's release CAS, so the
//! completion step, whose CAS acquires every join before it, reads it.
//!
//! # Handing the next flush on
//!
//! The completion step names a client whose target is `s + 1` by a CAS that sets a claim bit on exactly that target
//! word. The client may still be inside `join` with that target tentative (its state CAS then fails, since the
//! completion changed the state): `join` updates the target by CAS too, so it either sees the claim and leads `s + 1`
//! (its writes completed before it began to join, so before the submission) or replaced the target first and is
//! skipped. A claim is never set on a finished target (they are all at most `s`), so a later join is not misled.
//!
//! # Wakes
//!
//! Each client slot holds its target, a result word (`sequence << 20 | kind << 16 | error code`; `kind`: flushed,
//! failed, lead, retry) and a waker slot (`waker`: the `AtomicWaker` protocol). The completer raises the result word
//! with `fetch_max` (release; a result for an older sequence, written late by a completer that read a tentative target,
//! never hides a newer one) and then wakes; the waiter registers its waker and then rechecks the result word
//! (acquire). Both sides touch the waker slot with a read-modify-write, so either the register comes first and the
//! wake finds the waker, or the wake comes first and the recheck sees the result: no wake is lost.
//!
//! # Leaving
//!
//! A leader that cannot complete its flush (its future dropped, a core stopping) calls
//! [`abandon`](FlushGroup::abandon): the clients waiting for its sequence get [`Wake::Retry`] and join again, and the
//! next flush is handed on as by `complete`. A *waiting* client must keep polling until it gets a [`Wake`]: it may be
//! named the next leader, and the group would wait for it (the kernel never drops a waiting flush).
//!
//! # Limits
//!
//! Sequence numbers count from 1; result words hold their low 44 bits, and sequence 2^44 would mask to 0: the group
//! serves [`MAX_SEQ`] = 2^44 - 1 flushes (55 years at 10,000 device flushes a second, several times what a device
//! flush takes), and `join` panics rather than wrap. At most [`MAX_CLIENTS`] clients.

#![cfg_attr(not(test), no_std)]

mod sync;
mod waker;

use core::task::{Poll, Waker};

use sync::{AtomicU64, Ordering};
use waker::WakerSlot;

/// The last sequence a group submits (module docs, "Limits").
pub const MAX_SEQ: u64 = RES_SEQ_MASK;

/// Most clients a group can have (a [`Completed::woken`] count fits, and a client id is a `usize` index).
pub const MAX_CLIENTS: usize = 1 << 16;

/// State word: bit 0 a flush is in flight, bit 1 a client waits for the next one, the rest the last submitted sequence.
const IN_FLIGHT: u64 = 1;
const PENDING: u64 = 2;
const SEQ_SHIFT: u32 = 2;
/// Target word: a completer named this client the leader of its target (set by CAS on exactly that target).
const CLAIMED: u64 = 1 << 63;

/// Result word: low 44 bits of the sequence, the kind, the error code.
const RES_SEQ_SHIFT: u32 = 20;
const RES_SEQ_MASK: u64 = (1 << 44) - 1;
const KIND_SHIFT: u32 = 16;
const KIND_OK: u64 = 0;
const KIND_ERR: u64 = 1;
const KIND_LEAD: u64 = 2;
const KIND_RETRY: u64 = 3;

/// What [`FlushGroup::join`] made of a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// Submit flush `s` now, then [`complete`](FlushGroup::complete) it (or [`abandon`](FlushGroup::abandon) it).
    Lead(u64),
    /// Poll until flush `t` (the next one submitted) completes or the client is made its leader.
    Wait(u64),
}

/// What a waiting client learned ([`FlushGroup::poll`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// Its flush completed: `Ok`, or failed with the leader's error code.
    Flushed(Result<(), u16>),
    /// It now leads its target: submit the device flush, then complete it.
    Lead,
    /// The flush's leader left without a result: join again.
    Retry,
}

/// Who submits the next flush after a completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Nobody waits: the group is idle.
    Idle,
    /// Flush `seq` was submitted for the clients that waited; `client` was woken as its leader.
    Handed { seq: u64, client: usize },
    /// Flush `seq` was submitted but no waiting client could be found to lead it (a group misused: a waiter outside the
    /// scanned clients): the completing client leads it itself.
    Me(u64),
}

/// What [`FlushGroup::complete`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completed {
    /// Clients whose target this flush was (given the result; their waker woken if registered).
    pub released: usize,
    pub next: Next,
}

/// A client's slot: its own cache line (the completer writes it, the client polls it).
#[repr(align(64))]
struct Slot {
    /// The sequence the client's last join targets (written by the client only).
    target: AtomicU64,
    /// The last result published to the client (written by completers).
    result: AtomicU64,
    waker: WakerSlot,
}

impl Slot {
    #[cfg(not(loom))]
    const fn new() -> Slot {
        Slot { target: AtomicU64::new(0), result: AtomicU64::new(0), waker: WakerSlot::new() }
    }

    #[cfg(loom)]
    fn new() -> Slot {
        Slot { target: AtomicU64::new(0), result: AtomicU64::new(0), waker: WakerSlot::new() }
    }
}

/// The state word on its own cache line.
#[repr(align(64))]
struct Padded(AtomicU64);

/// The flush group of `N` clients (module docs). Meant for a `static`; every method takes `&self`. `repr(C)`: the state
/// word first, then one line per client.
#[repr(C)]
pub struct FlushGroup<const N: usize> {
    state: Padded,
    slots: [Slot; N],
}

fn result_word(seq: u64, kind: u64, code: u16) -> u64 {
    (seq & RES_SEQ_MASK) << RES_SEQ_SHIFT | kind << KIND_SHIFT | u64::from(code)
}

fn outcome_word(seq: u64, r: Result<(), u16>) -> u64 {
    match r {
        Ok(()) => result_word(seq, KIND_OK, 0),
        Err(code) => result_word(seq, KIND_ERR, code),
    }
}

impl<const N: usize> FlushGroup<N> {
    const CHECK: () = assert!(N > 0 && N <= MAX_CLIENTS, "flushgroup: 1..=MAX_CLIENTS clients");

    /// An idle group: nothing submitted yet.
    #[cfg(not(loom))]
    pub const fn new() -> Self {
        let () = Self::CHECK;
        FlushGroup { state: Padded(AtomicU64::new(0)), slots: [const { Slot::new() }; N] }
    }

    /// An idle group (loom's atomics are not `const`).
    #[cfg(loom)]
    pub fn new() -> Self {
        let () = Self::CHECK;
        FlushGroup { state: Padded(AtomicU64::new(0)), slots: core::array::from_fn(|_| Slot::new()) }
    }

    /// Joins the next flush submitted from now on (module docs). `client < N`, and the client is not joined already.
    ///
    /// # Panics
    ///
    /// If `client >= N`, or the group has submitted [`MAX_SEQ`] flushes.
    pub fn join(&self, client: usize) -> Join {
        let slot = &self.slots[client];
        // Only this client writes its target, apart from a completer's claim bit. A claim left from a flush this client
        // led earlier is kept in `mine`: no completer claims a finished target, so the first CAS cannot fail on it.
        let mut mine = slot.target.load(Ordering::Relaxed);
        let mut cur = self.state.0.load(Ordering::Relaxed);
        loop {
            let target = (cur >> SEQ_SHIFT) + 1;
            // A target past it would mask to an old one in the result word (one compare per join).
            assert!(target <= MAX_SEQ, "flushgroup: sequence numbers used up");
            // Published by the release CAS below (the completer's CAS acquires it). A CAS, not a store: a completer
            // may have claimed the tentative target of an earlier round of this loop (module docs, "Handing ... on").
            if let Err(claimed) = slot.target.compare_exchange(mine, target, Ordering::AcqRel, Ordering::Acquire) {
                debug_assert_eq!(claimed, mine | CLAIMED);
                return Join::Lead(mine);
            }
            mine = target;
            let (new, lead) =
                if cur & IN_FLIGHT == 0 { (target << SEQ_SHIFT | IN_FLIGHT, true) } else { (cur | PENDING, false) };
            match self.state.0.compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return if lead { Join::Lead(target) } else { Join::Wait(target) },
                Err(actual) => cur = actual,
            }
        }
    }

    /// What client `client` waiting for `target` has learned, if anything (no waker registered).
    pub fn check(&self, client: usize, target: u64) -> Option<Wake> {
        let r = self.slots[client].result.load(Ordering::Acquire);
        if r >> RES_SEQ_SHIFT != target & RES_SEQ_MASK {
            return None;
        }
        Some(match (r >> KIND_SHIFT) & 3 {
            KIND_OK => Wake::Flushed(Ok(())),
            KIND_ERR => Wake::Flushed(Err(r as u16)),
            KIND_LEAD => Wake::Lead,
            _ => Wake::Retry,
        })
    }

    /// Polls a waiting client: its [`Wake`], or `Pending` with `waker` registered (register, then recheck: a result
    /// published meanwhile is seen, module docs).
    pub fn poll(&self, client: usize, target: u64, waker: &Waker) -> Poll<Wake> {
        if let Some(w) = self.check(client, target) {
            return Poll::Ready(w);
        }
        self.slots[client].waker.register(waker);
        match self.check(client, target) {
            Some(w) => Poll::Ready(w),
            None => Poll::Pending,
        }
    }

    /// The leader `client` of flush `seq` reports its device result: the clients waiting for `seq` get it, and the next
    /// flush is handed to a waiting client if any joined meanwhile (module docs). `scan` is how many clients (from 0)
    /// may be waiting (the kernel: its cores' clients).
    ///
    /// # Panics
    ///
    /// If `seq` is not the flush in flight (debug builds), or `scan > N`.
    pub fn complete(&self, client: usize, seq: u64, result: Result<(), u16>, scan: usize) -> Completed {
        self.finish(client, seq, outcome_word(seq, result), scan)
    }

    /// The leader `client` of flush `seq` leaves without a result (module docs, "Leaving"): its waiters join again.
    pub fn abandon(&self, client: usize, seq: u64, scan: usize) -> Completed {
        self.finish(client, seq, result_word(seq, KIND_RETRY, 0), scan)
    }

    fn finish(&self, client: usize, seq: u64, word: u64, scan: usize) -> Completed {
        // The scan reads one slot line per client: `scan` lines (the kernel: cores * 4) per completed flush, i.e. per
        // device flush (milliseconds), never per request.
        let slots = &self.slots[..scan];
        let mut cur = self.state.0.load(Ordering::Relaxed);
        loop {
            debug_assert!(cur & IN_FLIGHT != 0 && cur >> SEQ_SHIFT == seq, "flushgroup: {seq} is not in flight");
            let new = if cur & PENDING != 0 { (seq + 1) << SEQ_SHIFT | IN_FLIGHT } else { seq << SEQ_SHIFT };
            // Acquire: every join before this step published its target; release: the next leader's submission (and
            // the results below) come after it.
            match self.state.0.compare_exchange_weak(cur, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        let handoff = cur & PENDING != 0;
        let mut released = 0;
        let mut leader = None;
        for (c, slot) in slots.iter().enumerate() {
            if c == client {
                continue;
            }
            let t = slot.target.load(Ordering::Relaxed) & !CLAIMED;
            if t == seq {
                slot.result.fetch_max(word, Ordering::Release);
                slot.waker.wake();
                released += 1;
            } else if handoff
                && leader.is_none()
                && t == seq + 1
                && slot.target.compare_exchange(t, t | CLAIMED, Ordering::AcqRel, Ordering::Relaxed).is_ok()
            {
                // Named the leader: a waiter sees the result word, a client still in `join`'s loop the claim bit.
                slot.result.fetch_max(result_word(seq + 1, KIND_LEAD, 0), Ordering::Release);
                slot.waker.wake();
                leader = Some(c);
            }
        }
        let next = match (handoff, leader) {
            (false, _) => Next::Idle,
            (true, Some(c)) => Next::Handed { seq: seq + 1, client: c },
            (true, None) => Next::Me(seq + 1),
        };
        Completed { released, next }
    }

    /// The last submitted sequence and whether it is in flight (diagnostics, tests).
    pub fn submitted(&self) -> (u64, bool) {
        let s = self.state.0.load(Ordering::Acquire);
        (s >> SEQ_SHIFT, s & IN_FLIGHT != 0)
    }
}

impl<const N: usize> Default for FlushGroup<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
