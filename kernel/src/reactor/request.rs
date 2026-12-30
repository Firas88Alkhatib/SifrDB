//! Cross-core request/response over the ring mesh: [`request`] sends a message with a fresh request id in its `tag`
//! and returns a future that completes when the destination's reply (same `tag`) arrives here.
//!
//! **Requester.** A per-core table of [`PENDING`] entries. An entry is taken when the request is first polled and
//! freed only once the destination's answer to it has been read here: the reply (taken by the future), or the
//! destination's "no reply" answer. A request dropped before that (e.g. by [`timeout`](super::timeout)) leaves its
//! entry *abandoned*: still counted against the table, freed when the late answer arrives (a late reply is counted as
//! stale). The tag is (entry generation << 16 | entry index), and the generation is bumped on every free, so an answer
//! matches only the request it was for; an answer from another core than the request's destination is stale too. No
//! allocation: the reply is stored in the entry, the waiting task's waker too.
//!
//! **Destination.** The run loop's mesh poll hands each message to [`dispatch`]: an answer completes its entry; any
//! other message goes to the handler for its `kind` in the static [`HANDLERS`] table (`fn(source, &request) ->
//! Option<reply>`), synchronously, inside the poll. A request (`FLAG_REQUEST`) always gets exactly one answer with
//! its tag: the handler's reply, an empty `FLAG_NO_REPLY` answer if the handler returns `None` (the requester keeps
//! waiting, and times out), or an empty `FLAG_NO_HANDLER` reply for a kind with no handler. A message without
//! `FLAG_REQUEST` is one-way: the handler runs, nothing is sent back (one of a kind with no handler is dropped and
//! counted, `reactor::unknown_kinds`).
//!
//! # Reply room (no deadlock between two cores)
//!
//! Invariant, per ordered pair (A, B) of cores using the reactor's senders: the ring B → A holds at most
//! `RING_CAPACITY / 2` non-answers (requests and [`notify`] messages) and at most `PENDING = RING_CAPACITY / 2`
//! answers, so an answer always fits:
//! - answers: B answers only A's requests, one answer each, and each holds one of A's `PENDING` entries until A has
//!   read its answer (abandoned entries included);
//! - non-answers: [`request`] and [`notify`] send only while the ring has more than half its slots free, and refuse
//!   (`Full`: the request retries on its next poll, `notify` hands the message back) otherwise.
//!
//! So a core never has to hold back an answer for want of room, and two cores can't end up each waiting for the other
//! to read. Raw `mesh::send` users are outside the invariant; for them the deferred-reply queue and the per-source
//! read limit (`Reactor::read_limit`) still keep a stalled peer from stopping the others.
//!
//! **Later answers.** A handler that cannot answer yet (the key-value owner waiting for its write-ahead log to make a
//! write durable, roadmap 6.2) returns [`Reply::Later`], keeps the request's source and tag, and answers exactly once
//! later with [`answer`]. Nothing on the requester's side changes, and the reply-room invariant still holds: the
//! request keeps its entry in the requester's table until that answer is read, so the answer counts against the same
//! `PENDING` budget as any other. [`answer`] refuses (hands the reply back) only for raw `mesh::send` traffic outside the
//! invariant; the caller keeps the reply and tries again.

use core::{
    cell::Cell,
    future::Future,
    pin::Pin,
    ptr,
    task::{Context, Poll, Waker},
};

use super::{PENDING, Reactor, bump, local};
use crate::mesh::{self, Message, SendError};

/// The message is a request: the destination replies with the same `tag`.
pub const FLAG_REQUEST: u32 = 1 << 31;
/// The message is a reply to this core's request `tag`.
pub const FLAG_REPLY: u32 = 1 << 30;
/// A reply: the destination has no handler for the request's kind.
pub const FLAG_NO_HANDLER: u32 = 1 << 29;
/// An answer that is not a reply: the destination's handler returned no reply (the request keeps waiting, so it times
/// out). It frees the request's entry once the request has given up.
pub const FLAG_NO_REPLY: u32 = 1 << 28;
/// Flags the reactor owns; a handler's reply keeps the others.
const REACTOR_FLAGS: u32 = FLAG_REQUEST | FLAG_REPLY | FLAG_NO_HANDLER | FLAG_NO_REPLY;

/// Free slots a ring must have for a non-answer (a request or a [`notify`]) to be sent on it: more than half (module
/// docs, "Reply room").
const NON_ANSWER_ROOM: usize = mesh::RING_CAPACITY / 2;
const _: () = assert!(PENDING <= mesh::RING_CAPACITY - NON_ANSWER_ROOM, "answers must always fit");

/// Message kinds with a handler (index into [`HANDLERS`]).
pub mod kinds {
    /// Replies with the request's payload, except `payload[5]`, which carries the replying core's index.
    pub const ECHO: u32 = 1;
    /// A key-value command for the owner of its key (`kv`, roadmap 4.5): executed there, the outcome replied.
    pub const KV: u32 = 2;
    /// One-way: loans of values that the requester is done with, given back to their owner (`kv`).
    pub const KV_RELEASE: u32 = 3;
    /// One-way: a received frame for the core that owns its flow (`net::forward`, receive steering).
    pub const NET_FRAME: u32 = 4;
    /// One-way: print this core's storage counters (`kv::handle_report`, the quiet-period report).
    pub const KV_REPORT: u32 = 5;
    /// One-way: holds of a multi-key write's parts that their walk is done with, released on their owner
    /// (`kv::jobs::handle_unhold`, ADR 0012).
    pub const KV_UNHOLD: u32 = 6;
    /// Request: answered once a multi-key write's part (its log tag in `payload[0]`) is durable on this core
    /// (`kv::wal::handle_sync`, ADR 0012).
    pub const KV_SYNC: u32 = 7;
    /// Test builds: never replies.
    #[cfg(test)]
    pub const TEST_SILENT: u32 = 13;
    /// Test builds: one-way note, counted by the receiving core (`reactor::tests`).
    #[cfg(test)]
    pub const TEST_NOTE: u32 = 14;
    /// One more than the largest kind with a handler.
    pub const COUNT: usize = 16;
}

/// A message handler: runs on the destination core inside its mesh poll, with the source core and the message;
/// returns the reply to a request (ignored for one-way messages). It may `mesh::send`, wake tasks and spawn, but not
/// poll the mesh or `block_on`.
pub type Handler = fn(src: usize, message: &Message) -> Reply;

/// A handler's answer to a request (ignored for one-way messages).
#[derive(Clone, Copy, Debug)]
pub enum Reply {
    /// The reply, sent now.
    Now(Message),
    /// No reply: an empty `FLAG_NO_REPLY` answer (the requester keeps waiting and times out).
    None,
    /// The handler answers later with [`answer`] (module docs): nothing is sent now.
    Later,
}

impl From<Option<Message>> for Reply {
    fn from(reply: Option<Message>) -> Reply {
        reply.map_or(Reply::None, Reply::Now)
    }
}

/// The handler of each message kind.
static HANDLERS: [Option<Handler>; kinds::COUNT] = {
    let mut table: [Option<Handler>; kinds::COUNT] = [None; kinds::COUNT];
    table[kinds::ECHO as usize] = Some(echo);
    table[kinds::KV as usize] = Some(crate::kv::handle_request);
    table[kinds::KV_RELEASE as usize] = Some(crate::kv::handle_release);
    table[kinds::NET_FRAME as usize] = Some(crate::net::forward::handle_frame);
    table[kinds::KV_REPORT as usize] = Some(crate::kv::handle_report);
    table[kinds::KV_UNHOLD as usize] = Some(crate::kv::jobs::handle_unhold);
    table[kinds::KV_SYNC as usize] = Some(crate::kv::wal::handle_sync);
    #[cfg(test)]
    {
        table[kinds::TEST_SILENT as usize] = Some(super::tests::silent);
        table[kinds::TEST_NOTE as usize] = Some(super::tests::note);
    }
    table
};

fn echo(_: usize, request: &Message) -> Reply {
    let mut reply = *request;
    reply.payload[5] = crate::cpu::get_cpu_id() as u64;
    Reply::Now(reply)
}

/// Why a [`request`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// The reactor (or the mesh) is not up yet.
    NotReady,
    /// The destination is this core or does not exist.
    NoSuchCore,
    /// This core already has `PENDING` requests in flight: retry later.
    Busy,
    /// The destination has no handler for the request's kind.
    NoHandler,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EntryState {
    Free,
    /// Sent, no reply yet.
    Waiting,
    /// The reply is in `reply`.
    Replied,
    /// The request was dropped before its answer arrived: freed when the answer is read.
    Abandoned,
}

/// One request in flight. Owner-core only (`Cell`s).
#[repr(C, align(64))]
struct Entry {
    reply: Cell<Message>,
    generation: Cell<u64>,
    /// The core the request went to: only its reply completes the entry.
    dst: Cell<usize>,
    waker: Cell<Option<Waker>>,
    state: Cell<EntryState>,
    /// The destination answered `FLAG_NO_REPLY`: no answer is still on its way, so dropping the request frees the
    /// entry.
    answered: Cell<bool>,
    next: Cell<u16>,
}

const NONE: u16 = u16::MAX;
const _: () = assert!(PENDING < NONE as usize && PENDING <= 1 << 16);

/// The table of this core's requests in flight.
pub(super) struct Pending {
    entries: [Entry; PENDING],
    free: Cell<u16>,
    in_flight: Cell<usize>,
}

fn tag(index: u16, generation: u64) -> u64 {
    (generation << 16) | u64::from(index)
}

impl Pending {
    /// # Safety
    ///
    /// `p` is valid for writes of a `Pending` and aligned.
    pub(super) unsafe fn init_in_place(p: *mut Pending) {
        // SAFETY: forwarded from the caller; each field is written once through a raw pointer.
        unsafe {
            let entries = ptr::addr_of_mut!((*p).entries).cast::<Entry>();
            for i in 0..PENDING {
                let next = if i + 1 < PENDING { i as u16 + 1 } else { NONE };
                entries.add(i).write(Entry {
                    reply: Cell::new(Message::default()),
                    generation: Cell::new(1),
                    dst: Cell::new(usize::MAX),
                    waker: Cell::new(None),
                    state: Cell::new(EntryState::Free),
                    answered: Cell::new(false),
                    next: Cell::new(next),
                });
            }
            ptr::addr_of_mut!((*p).free).write(Cell::new(0));
            ptr::addr_of_mut!((*p).in_flight).write(Cell::new(0));
        }
    }

    pub(super) fn in_flight(&self) -> usize {
        self.in_flight.get()
    }

    fn alloc(&self, dst: usize) -> Option<(u16, u64)> {
        let index = self.free.get();
        let entry = self.entries.get(usize::from(index))?;
        self.free.set(entry.next.get());
        entry.state.set(EntryState::Waiting);
        entry.answered.set(false);
        entry.dst.set(dst);
        self.in_flight.set(self.in_flight.get() + 1);
        Some((index, entry.generation.get()))
    }

    /// Frees entry `index` if it still has `generation` (so its tag goes stale).
    fn free(&self, index: u16, generation: u64) {
        let Some(entry) = self.entries.get(usize::from(index)) else { return };
        if entry.generation.get() != generation || entry.state.get() == EntryState::Free {
            return;
        }
        entry.generation.set(generation + 1);
        entry.state.set(EntryState::Free);
        drop(entry.waker.take());
        entry.next.set(self.free.get());
        self.free.set(index);
        self.in_flight.set(self.in_flight.get() - 1);
    }

    /// The request (`index`, `generation`) was dropped: frees its entry if its answer was already read, otherwise
    /// leaves it abandoned until the answer arrives (module docs, "Reply room").
    fn abandon(&self, index: u16, generation: u64) {
        let Some(entry) = self.entries.get(usize::from(index)) else { return };
        if entry.generation.get() != generation {
            return;
        }
        match entry.state.get() {
            EntryState::Waiting if !entry.answered.get() => {
                entry.state.set(EntryState::Abandoned);
                drop(entry.waker.take());
            }
            EntryState::Free | EntryState::Abandoned => {}
            EntryState::Waiting | EntryState::Replied => self.free(index, generation),
        }
    }

    /// Handles an answer (from core `src`) to the entry its tag names: stores a reply and wakes the waiting task,
    /// records a `FLAG_NO_REPLY` answer, frees an abandoned entry. `false` (counted as stale by the caller) if it
    /// matched no request, or was a late reply to an abandoned one.
    fn complete(&self, src: usize, answer: Message) -> bool {
        let index = (answer.tag & 0xFFFF) as usize;
        let generation = answer.tag >> 16;
        let Some(entry) = self.entries.get(index) else { return false };
        if entry.generation.get() != generation || entry.dst.get() != src {
            return false;
        }
        let no_reply = answer.flags & FLAG_NO_REPLY != 0;
        match entry.state.get() {
            EntryState::Waiting if no_reply => {
                entry.answered.set(true);
                true
            }
            EntryState::Waiting => {
                entry.reply.set(answer);
                entry.state.set(EntryState::Replied);
                if let Some(waker) = entry.waker.take() {
                    waker.wake();
                }
                true
            }
            EntryState::Abandoned => {
                self.free(index as u16, generation);
                no_reply
            }
            EntryState::Free | EntryState::Replied => false,
        }
    }

    /// The reply for entry (`index`, `generation`) if it arrived (the entry is then freed); otherwise records `waker`.
    fn take_reply(&self, index: u16, generation: u64, waker: &Waker) -> Option<Message> {
        let entry = self.entries.get(usize::from(index))?;
        if entry.generation.get() != generation {
            return None;
        }
        if entry.state.get() == EntryState::Replied {
            let reply = entry.reply.get();
            self.free(index, generation);
            return Some(reply);
        }
        let current = entry.waker.take();
        entry.waker.set(Some(match current {
            Some(w) if w.will_wake(waker) => w,
            _ => waker.clone(),
        }));
        None
    }
}

/// A future for the reply to one request ([`request`]).
#[must_use = "a request is sent only when the future is polled"]
pub struct Request {
    dst: usize,
    message: Message,
    state: RequestState,
}

#[derive(Clone, Copy)]
enum RequestState {
    /// Not sent yet (first poll, or the ring was full).
    Unsent,
    /// Sent; the reply goes to entry (`index`, `generation`) of `core`'s table.
    Sent {
        index: u16,
        generation: u64,
        core: usize,
    },
    Done,
}

/// Sends `message` to core `dst` as a request (on the first poll; its `tag` and the reactor's flags are replaced) and
/// resolves to the reply. Errors: `NoSuchCore`, `NotReady`, `Busy` (too many in flight here) at once, `NoHandler`
/// from the destination. A full ring is retried on later polls (the task yields). Never completes if the destination
/// does not answer: wrap it in [`timeout`](super::timeout). Poll it on the core that created it.
pub fn request(dst: usize, message: Message) -> Request {
    Request { dst, message, state: RequestState::Unsent }
}

impl Request {
    /// Whether the message went out (a request that found the ring full stays unsent until a later poll). A caller
    /// that sends several requests to one core and needs them in order sends the next only once this one is sent.
    pub fn is_sent(&self) -> bool {
        !matches!(self.state, RequestState::Unsent)
    }
}

impl Future for Request {
    type Output = Result<Message, RequestError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(reactor) = local() else { return Poll::Ready(Err(RequestError::NotReady)) };
        match self.state {
            RequestState::Unsent => {
                let Some((index, generation)) = reactor.requests.alloc(self.dst) else {
                    return Poll::Ready(Err(RequestError::Busy));
                };
                let mut message = self.message;
                message.tag = tag(index, generation);
                message.flags = (message.flags & !REACTOR_FLAGS) | FLAG_REQUEST;
                match send_non_answer(self.dst, message) {
                    Ok(()) => {
                        // Records the waker (no reply can be there yet).
                        let _ = reactor.requests.take_reply(index, generation, cx.waker());
                        self.state = RequestState::Sent { index, generation, core: reactor.me };
                        Poll::Pending
                    }
                    Err(e) => {
                        reactor.requests.free(index, generation);
                        match e {
                            SendError::Full(_) => {
                                // The destination drains its ring in its next pass (or the ring has no room for a
                                // non-answer yet): try again then.
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                            SendError::NoSuchCore(_) => Poll::Ready(Err(RequestError::NoSuchCore)),
                            SendError::NotReady(_) => Poll::Ready(Err(RequestError::NotReady)),
                        }
                    }
                }
            }
            RequestState::Sent { index, generation, core } => {
                debug_assert_eq!(core, reactor.me, "a request polled on another core than the one that sent it");
                match reactor.requests.take_reply(index, generation, cx.waker()) {
                    Some(reply) => {
                        self.state = RequestState::Done;
                        Poll::Ready(if reply.flags & FLAG_NO_HANDLER != 0 {
                            Err(RequestError::NoHandler)
                        } else {
                            Ok(reply)
                        })
                    }
                    None => Poll::Pending,
                }
            }
            RequestState::Done => panic!("reactor::Request polled after it completed"),
        }
    }
}

impl Drop for Request {
    /// A request dropped before its answer (a timeout) abandons its entry: freed when the answer arrives (a late reply
    /// is then stale).
    fn drop(&mut self) {
        if let RequestState::Sent { index, generation, core } = self.state
            && let Some(reactor) = local()
        {
            debug_assert_eq!(core, reactor.me, "a request dropped on another core than the one that sent it");
            reactor.requests.abandon(index, generation);
        }
    }
}

/// Sends a non-answer (a request or a one-way message) to `dst` if its ring has the room the reply-room invariant
/// leaves for them (module docs); otherwise `Full`.
fn send_non_answer(dst: usize, message: Message) -> Result<(), SendError> {
    match mesh::room_to(dst, NON_ANSWER_ROOM + 1) {
        Some(room) if room <= NON_ANSWER_ROOM => Err(SendError::Full(message)),
        // `None` (no such core, mesh not up): `send` returns the right error.
        _ => mesh::send(dst, message),
    }
}

/// Sends `message` to core `dst` as a one-way message (its reactor flags cleared): `dst`'s handler for its kind runs,
/// nothing comes back. Refused with `Full` (message handed back; retry later, e.g. after yielding) while the ring to
/// `dst` is more than half full, which keeps room for answers (module docs, "Reply room"). Use this, not raw
/// `mesh::send`, from reactor code. No allocation.
pub fn notify(dst: usize, mut message: Message) -> Result<(), SendError> {
    message.flags &= !REACTOR_FLAGS;
    send_non_answer(dst, message)
}

/// Answers request `tag` of core `dst` with `reply`, for a handler that returned [`Reply::Later`] (exactly once per
/// such request; the reactor's flags in `reply` are replaced). On this core, from a handler, a task or a device poll.
/// `Err` hands the reply back when the ring to `dst` is full (only raw `mesh::send` traffic, outside the reply-room
/// invariant, can fill it): keep it and try again later.
pub fn answer(dst: usize, tag: u64, reply: Message) -> Result<(), Message> {
    let answer = Message { tag, flags: (reply.flags & !REACTOR_FLAGS) | FLAG_REPLY, ..reply };
    match mesh::send(dst, answer) {
        Ok(()) => {
            if let Some(reactor) = local() {
                bump(&reactor.stats().served, 1);
            }
            Ok(())
        }
        // `NoSuchCore`/`NotReady`: `dst` sent the request, so it exists and the mesh is up; nothing to retry.
        Err(mesh::SendError::Full(_)) => Err(reply),
        Err(_) => Ok(()),
    }
}

/// Handles one message from core `src` (inside the run loop's mesh poll).
pub(super) fn dispatch(reactor: &Reactor, src: usize, message: Message) {
    if message.flags & (FLAG_REPLY | FLAG_NO_REPLY) != 0 {
        if !reactor.requests.complete(src, message) {
            bump(&reactor.stats().stale_replies, 1);
        }
        return;
    }
    let handler = HANDLERS.get(message.kind as usize).copied().flatten();
    let reply = handler.map(|h| h(src, &message));
    if message.flags & FLAG_REQUEST == 0 {
        if handler.is_none() {
            bump(&reactor.stats().unknown_kinds, 1);
        }
        return;
    }
    // Exactly one answer per request (module docs).
    let (reply, flags) = match reply {
        None => (Message::new(message.kind, 0), FLAG_REPLY | FLAG_NO_HANDLER),
        Some(Reply::None) => (Message::new(message.kind, 0), FLAG_NO_REPLY),
        Some(Reply::Now(reply)) => (reply, FLAG_REPLY),
        // `answer` sends it (and counts it served).
        Some(Reply::Later) => return,
    };
    let answer = Message { tag: message.tag, flags: (reply.flags & !REACTOR_FLAGS) | flags, ..reply };
    reactor.send_reply(src, answer);
    bump(&reactor.stats().served, 1);
}
