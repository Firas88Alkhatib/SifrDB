//! The per-core reactor (roadmap 2.3, ADR 0005): one allocation-free async executor (`crates/exec`) per core, in that
//! core's own memory, and the polling run loop around it.
//!
//! # Run loop
//!
//! Each pass ([`Reactor::turn`]): serve `run_on` control calls (APs), poll the ring mesh (one batch of at most
//! [`POLL_BATCH`] messages, dispatched to the request/reply logic in `request`), expire due timers (waking their
//! tasks; before the mesh, the tasks that paused in [`next_turn`]), then poll at most [`TASK_BUDGET`] ready tasks, so a
//! busy task set can't starve I/O polling; then ring the doorbells the pass owes (below). A core that owns devices (a NIC queue pair, an NVMe queue pair; ADR 0003) also
//! polls each once per pass, last, in [`DeviceSlot`] order ([`set_device_poll`]; a fixed set of slots, no allocation
//! on the hot path). When passes have found nothing for [`IDLE_POLL`] ([`IDLE_SPIN`] on a core with a network device), the
//! core sleeps ([`Reactor::sleep`]): with interrupts off it first asks each of its devices, in reverse slot order, to
//! interrupt it when work arrives ([`DevicePoll::arm`]; one that cannot, or that is busy, keeps the core polling: the devices armed before it
//! are disarmed again, ADR 0003), announces the sleep on its [`exec::SleepFlag`] (swap, full fence), re-checks every
//! input (ready tasks and remote wakes, pending calls, the inbound rings it would read, due timers, every device's
//! queue: [`DevicePoll::has_pending`], and the earliest device deadline), and if all are empty arms the LAPIC one-shot
//! for the next deadline (if any) and runs `sti; hlt`. STI's interrupt shadow means an IPI or device interrupt that
//! arrives after the re-check still ends the `hlt`. After the sleep, whatever ended it, every device suppresses its
//! interrupt again ([`DevicePoll::disarm`]): under load there is no device interrupt at all (ADR 0009).
//!
//! **The time of a pass.** Each pass reads the clock once, at its top (one TSC reading, [`Pass`]): that reading is
//! what its timers are judged by (one that comes due later in the pass fires in the next; the sleep re-check reads the
//! clock afresh), what the idle period is measured with ([`Idle`]), and, as Unix milliseconds, this core's cached
//! wall-clock time ([`now_ms`], ADR 0013 "One clock per core"): what every command of the pass judges key expiry by.
//! It never goes back on a core. `block_on` refreshes it before every poll of its future.
//!
//! **Doorbells per pass.** A mesh `send` or remote wake made inside a pass (by a handler or a task) only sets the
//! destination's bit in this core's doorbell mask; the pass ends with one fence (`exec::publish_fence`) and one load
//! of each marked core's sleep flag. Outside a pass (the BSP outside `block_on`, `run_on` bodies, a `run_on` wait, raw
//! mesh users) every send checks at once.
//!
//! **Reading only what it can answer.** A reply goes back on the ring to the request's source. The loop reads a
//! source's ring only while no reply to that source is deferred, and takes at most as many messages as the ring back
//! has room for (at least one), within the deferred queue's free room; the sleep re-check ignores rings it would not
//! read (a deferred reply arms a retry timer instead). So a peer that stops reading stalls only its own traffic.
//!
//! What wakes a sleeping core: a `run_on` call (its own IPI, `CALL_VECTOR`), a mesh message or a remote task wake
//! (the sender sees the sleep flag and sends the doorbell IPI `WAKE_VECTOR`, at most one per announced sleep), its
//! device (`DEVICE_VECTOR`, an MSI-X aimed at this core), or the LAPIC timer (`TIMER_VECTOR`). The handlers only count
//! and EOI; the loop finds the work. Per core: [`halts`], [`device_wakes`] (halts its device's interrupt ended) and
//! [`spurious_wakes`] (of those, the ones whose next pass found nothing).
//!
//! # Who runs it
//!
//! Every AP enters the loop after per-core init and `reactor::init` (`call::serve` hands over), and never leaves it.
//! The BSP keeps running the boot path and the tests; it drives its own executor only inside [`block_on`] (which runs
//! the same loop, minus `run_on` serving, until its future completes). So tasks spawned on the BSP, requests to the BSP
//! and remote wakes of BSP tasks make progress only while the BSP is in `block_on`. The BSP joins the reactor for good
//! in a later task.
//!
//! # Rules
//!
//! Not from interrupt handlers (spawn, wakes, requests, timers all use this core's state without locks). `block_on` is
//! not reentrant: not from inside a task, a message handler, or another `block_on` (each panics). A task may call
//! `run_on`; while it waits, this core serves incoming calls but runs no tasks (the wait first rings the doorbells
//! the pass owes). A task or handler must not spin waiting for another core: its pass's doorbells go out only when
//! the pass ends.
//!
//! # Memory
//!
//! Per core, one heap allocation made by that core (`Reactor`): the executor (`TASKS` slots of `TASK_SLOT` bytes,
//! ≈ 140 KiB), the timer heap, the pending-request table and the deferred-reply queue, ≈ 171 KiB in all (logged by
//! `init`). Per core in statics: its sleep flag and its counters, each on its own 128-byte block.

mod next_turn;
mod request;
mod timer;

#[cfg(test)]
mod tests;

use alloc::{alloc::Layout, boxed::Box, vec::Vec};
use core::{
    cell::{Cell, UnsafeCell},
    future::Future,
    mem::{MaybeUninit, offset_of},
    pin::{Pin, pin},
    ptr,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use exec::{Inbox, SleepFlag, TimerHeap};
use spin::Once;
use x86_64::instructions::interrupts;

pub use exec::TaskId;
pub use next_turn::{NextTurn, next_turn};
pub use request::{
    FLAG_NO_HANDLER, FLAG_NO_REPLY, FLAG_REPLY, FLAG_REQUEST, Handler, Reply, Request, RequestError, answer, kinds,
    notify, request,
};
pub use timer::{Elapsed, Sleep, Timeout, sleep, sleep_until, timeout};

use crate::{
    cpu::{
        apic_id_of, cpu_count, get_cpu_id,
        idt::{TIMER_VECTOR, WAKE_VECTOR},
        per_cpu::{PerCPU, get_cpu_info, with_local_apic},
        smp::call::{self, CallError, run_on, run_on_all},
    },
    mesh,
    time::{self, Duration},
};

/// Task slots per core.
pub const TASKS: usize = 256;
/// Bytes of one task slot: the largest future `spawn` accepts (a request with a timeout fits easily).
pub const TASK_SLOT: usize = 512;
/// Timers per core (one per sleeping `sleep`/`timeout`).
pub const TIMERS: usize = 256;
/// Requests in flight per core. At most half a ring, so the replies to them and this core's own requests to the same
/// peer fit one ring together.
pub const PENDING: usize = mesh::RING_CAPACITY / 2;
/// Most messages one pass takes from the mesh.
pub const POLL_BATCH: usize = 64;
/// Most task polls in one pass.
pub const TASK_BUDGET: usize = 64;
/// How long a run loop keeps polling after its last work before it sleeps (see `Idle`).
pub const IDLE_POLL: Duration = Duration::from_micros(100);
/// The same for a core with a device (ADR 0009): after this long without work it arms the device's interrupt and
/// sleeps. Longer keeps the next request's latency at a pass instead of an interrupt delivery (or, for a request
/// forwarded from another core, a doorbell IPI) for longer after the last one, and costs the core (and its host
/// thread) for that long. Measured over tap (`cargo xtask bench`, 4 serving cores, nested KVM): 50 µs cost 40 % of
/// unpipelined single-client SET/GET (every request woke the key's owner core by IPI), 200 µs 30 %, 1 ms 20 %; the
/// loaded cases were within noise for all three.
pub const IDLE_SPIN: Duration = Duration::from_micros(1000);
/// Replies that found their ring full, kept for the next pass.
const DEFERRED: usize = POLL_BATCH;
/// How soon a core with deferred replies retries when it would otherwise sleep (it gets no doorbell when the peer
/// drains its ring).
const DEFERRED_RETRY: Duration = Duration::from_micros(50);

const MAX_CPUS: usize = call::MAX_CPUS;
const _: () = assert!(MAX_CPUS <= exec::MAX_CORES, "a waker must be able to name every core");

/// The kernel's [`exec::Runtime`]: the current core from GS, this core's executor from `PerCPU`, other cores'
/// inboxes from a table built by `init`, doorbells by IPI.
pub struct Kernel;

type Exec = exec::Executor<Kernel, TASKS, TASK_SLOT>;

impl exec::Runtime for Kernel {
    #[inline]
    fn current_core() -> usize {
        get_cpu_id()
    }

    #[inline]
    fn wake_local(index: usize, generation: u64) {
        if let Some(reactor) = local() {
            reactor.exec.wake_local(index, generation);
        }
    }

    #[inline]
    fn wake_remote(core: usize, index: usize, generation: u64) {
        let Some(inbox) = INBOXES.get().and_then(|inboxes| inboxes.get(core)) else { return };
        // SAFETY: `init` stored the address of every core's inbox, inside its reactor, which is never freed.
        unsafe { &*(*inbox as *const Inbox<TASKS>) }.wake(index, generation);
        doorbell(core);
    }
}

/// Words of the per-pass doorbell mask (one bit per core).
const DOORBELL_WORDS: usize = MAX_CPUS.div_ceil(64);

/// One core's reactor. Built in place by that core in `init` (one heap allocation, never freed or moved, so the
/// executor in it is pinned); reached only through that core's `PerCPU` (GS), except the executor's inbox.
pub(crate) struct Reactor {
    exec: Exec,
    me: usize,
    timers: OwnerCell<TimerHeap<Waker, TIMERS>>,
    requests: request::Pending,
    deferred: OwnerCell<Deferred>,
    /// Tasks that wait for the next pass ([`next_turn`]).
    paused: next_turn::Paused,
    /// The LAPIC one-shot this core armed last. Re-armed unless the deadline is the same, the timer has not fired
    /// since, and nothing else programmed the timer since (`LapicState::timer_epoch` unchanged).
    armed: Cell<Option<Armed>>,
    /// Inside a pass's batched part: sends and remote wakes mark `doorbells` instead of checking at once.
    batching: Cell<bool>,
    /// Cores this pass published work for (bit per core); rung at the end of the pass.
    doorbells: [Cell<u64>; DOORBELL_WORDS],
    /// Inside `block_on`.
    blocking: Cell<bool>,
    /// The devices this core polls every pass, by [`DeviceSlot`] ([`set_device_poll`]); each taken out while its
    /// `poll` runs.
    devices: [Cell<Option<Box<dyn DevicePoll>>>; DEVICE_SLOTS],
    /// Bit `slot` set: a device is installed there (also while it is taken out to run or to sleep).
    has_device: Cell<u8>,
    /// The last sleep ended with a device's interrupt: the next pass counts a spurious wake if it finds nothing.
    device_woke: Cell<bool>,
    /// Inside a device's `poll` or the sleep hooks: installing or removing one is refused
    /// (`DevicePollError::InPoll`).
    polling_device: Cell<bool>,
    /// Live [`LoopHold`]s: tasks of this core that other cores wait on; `block_on` does not return while any is live.
    holds: Cell<u32>,
    /// This core's cached wall-clock time in Unix milliseconds ([`now_ms`]): set at the top of every pass, never 0,
    /// never lowered.
    now_ms: Cell<u64>,
}

/// What `arm_timer` last armed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Armed {
    /// Deadline in ns of `time::now()`.
    deadline: u64,
    /// This core's timer-interrupt count when armed.
    fired: u64,
    /// `LapicState::timer_epoch` right after arming.
    epoch: u64,
}

/// A `RefCell` for one core's reactor state that can be built in place (the parts are KiB large, and a debug build
/// would copy them through the stack several times): [`with`](OwnerCell::with) lends `&mut T` for a closure and panics
/// if that closure (or anything it calls) asks again.
struct OwnerCell<T> {
    lent: Cell<bool>,
    value: UnsafeCell<T>,
}

impl<T> OwnerCell<T> {
    #[inline]
    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        assert!(!self.lent.replace(true), "reactor state re-entered (from a callback or an interrupt handler)");
        // SAFETY: `lent` was false, so no other `&mut` to the value exists, and it stays true until `f` returns. The
        // reactor is used only by its own core (it is not `Sync`, and only reached through this core's `PerCPU`).
        let result = f(unsafe { &mut *self.value.get() });
        self.lent.set(false);
        result
    }

    /// Writes the flag and returns where the value goes.
    ///
    /// # Safety
    ///
    /// `p` is valid for writes of `Self`; the caller then initializes the value through the returned pointer.
    unsafe fn init_in_place(p: *mut Self) -> *mut T {
        // SAFETY: forwarded from the caller.
        unsafe {
            ptr::addr_of_mut!((*p).lent).write(Cell::new(false));
            UnsafeCell::raw_get(ptr::addr_of!((*p).value))
        }
    }
}

/// Replies that found the requester's ring full: sent first thing in the next passes, in order per destination.
struct Deferred {
    items: [(usize, mesh::Message); DEFERRED],
    len: usize,
}

/// Per-core counters, written only by their core (plain load and store), readable from any core.
#[repr(C, align(128))]
struct Stats {
    /// Times the run loop came back from `hlt`.
    halts: AtomicU64,
    /// Sleeps announced (some end at the re-check, without `hlt`).
    announced: AtomicU64,
    /// Mesh messages dispatched.
    messages: AtomicU64,
    /// Requests answered (replies sent or deferred).
    served: AtomicU64,
    /// Replies that matched no waiting request (it timed out or was dropped).
    stale_replies: AtomicU64,
    /// `sleep`s that found the timer heap full (they poll instead).
    timer_overflows: AtomicU64,
    /// One-way messages of a kind with no handler (dropped).
    unknown_kinds: AtomicU64,
    /// Passes that polled devices (one per pass while any device is installed).
    device_polls: AtomicU64,
    /// Halts its device's interrupt ended (`DEVICE_VECTOR` handled during the halt).
    device_wakes: AtomicU64,
    /// Of `device_wakes`, those whose next pass found nothing (an interrupt the device had decided on before the
    /// suppression, or a frame the re-check had already seen).
    spurious_wakes: AtomicU64,
    /// Sleeps called off, by reason ([`SleepCallOffs`]).
    calloff_busy: AtomicU64,
    calloff_cannot_arm: AtomicU64,
    calloff_work: AtomicU64,
    calloff_past_deadline: AtomicU64,
}

impl Stats {
    const fn new() -> Stats {
        Stats {
            halts: AtomicU64::new(0),
            announced: AtomicU64::new(0),
            messages: AtomicU64::new(0),
            served: AtomicU64::new(0),
            stale_replies: AtomicU64::new(0),
            timer_overflows: AtomicU64::new(0),
            unknown_kinds: AtomicU64::new(0),
            device_polls: AtomicU64::new(0),
            device_wakes: AtomicU64::new(0),
            spurious_wakes: AtomicU64::new(0),
            calloff_busy: AtomicU64::new(0),
            calloff_cannot_arm: AtomicU64::new(0),
            calloff_work: AtomicU64::new(0),
            calloff_past_deadline: AtomicU64::new(0),
        }
    }
}

/// Bumps an owner-written counter without a locked instruction.
#[inline(always)]
fn bump(counter: &AtomicU64, by: u64) {
    counter.store(counter.load(Ordering::Relaxed) + by, Ordering::Relaxed);
}

/// Each core's sleep flag, alone on a 128-byte block: every sender to that core loads it after each send.
static SLEEP: [SleepFlag; MAX_CPUS] = [const { SleepFlag::new() }; MAX_CPUS];
static STATS: [Stats; MAX_CPUS] = [const { Stats::new() }; MAX_CPUS];

/// Every core's inbox address, by CPU index (read-only after `init`).
static INBOXES: Once<Vec<usize>> = Once::new();

/// Global flags every pass reads, together on one 128-byte block that stays shared in every core's cache: `local()`
/// loads `ready` on every use, and `poll_mesh` loads `detached` on the same line, so the test hook costs no extra
/// line. Written only by `init` (once) and by [`detach_mesh`] (tests and diagnostics), never on the hot path.
#[repr(C, align(128))]
struct Global {
    /// Set once every core has its reactor.
    ready: AtomicBool,
    /// Holders of [`detach_mesh`] guards: while nonzero no reactor polls the mesh.
    detached: AtomicUsize,
}

static GLOBAL: Global = Global { ready: AtomicBool::new(false), detached: AtomicUsize::new(0) };

#[inline(always)]
fn detached() -> bool {
    GLOBAL.detached.load(Ordering::Relaxed) != 0
}

/// This core's reactor, once `init` is done.
#[inline(always)]
fn local() -> Option<&'static Reactor> {
    if !GLOBAL.ready.load(Ordering::Acquire) {
        return None;
    }
    let reactor: *const Reactor;
    // SAFETY: `ready` is set only after `init`, which runs after `smp::init`: every core then ran `per_cpu_init` (GS
    // points at its `PerCPU`, `repr(C)`) and stored its reactor pointer at this offset (in `setup`, on that core).
    unsafe {
        core::arch::asm!(
            "mov {p}, qword ptr gs:[{offset}]",
            p = out(reg) reactor,
            offset = const offset_of!(PerCPU, reactor),
            options(nostack, preserves_flags, readonly),
        );
    }
    // SAFETY: the reactor is never freed or moved; shared access is fine (its mutable parts are `Cell`s and
    // `RefCell`s, used only by this core).
    unsafe { reactor.as_ref() }
}

/// Whether this core's reactor is ready (`call::serve` then hands the AP to [`run_ap`]).
pub(crate) fn ready_here() -> bool {
    local().is_some()
}

/// Call after publishing work for core `cpu` (a mesh message, an inbox mark): rings its doorbell if it announced a
/// sleep. Inside a pass of this core's loop it only marks `cpu` (the pass rings once at its end); otherwise a full
/// fence and one load of `cpu`'s sleep flag, and the IPI only if it sleeps.
#[inline]
pub(crate) fn doorbell(cpu: usize) {
    if let Some(reactor) = local()
        && reactor.batching.get()
    {
        if let Some(word) = reactor.doorbells.get(cpu / 64) {
            word.set(word.get() | 1 << (cpu % 64));
        }
        return;
    }
    if let Some(flag) = SLEEP.get(cpu)
        && flag.needs_doorbell()
    {
        send_doorbell(cpu);
    }
}

/// Rings the doorbells this core's current pass owes and stops batching until the guard is dropped: for code that
/// waits inside a pass (`run_on`'s wait), so the cores it sent to don't sleep through the wait.
pub(crate) fn unbatched() -> Unbatched {
    let Some(reactor) = local() else { return Unbatched(false) };
    let was = reactor.batching.replace(false);
    if was {
        reactor.flush_doorbells();
    }
    Unbatched(was)
}

/// Guard of [`unbatched`]: batching resumes when dropped.
pub(crate) struct Unbatched(bool);

impl Drop for Unbatched {
    fn drop(&mut self) {
        if self.0
            && let Some(reactor) = local()
        {
            reactor.batching.set(true);
        }
    }
}

#[cold]
fn send_doorbell(cpu: usize) {
    let Some(apic_id) = apic_id_of(cpu) else { return };
    // SAFETY: only cores past `per_cpu_init` publish work (the mesh and wakers exist after `smp::init`); the closure
    // does not re-enter `with_local_apic`; the target handles `WAKE_VECTOR` with an EOI. `write_icr` fences before an
    // x2APIC WRMSR, so the work is visible before the IPI.
    unsafe { with_local_apic(|lapic| lapic.send_ipi(apic_id, WAKE_VECTOR)) };
}

#[inline]
fn now_ns() -> u64 {
    time::now().as_nanos()
}

/// This core's LAPIC timer interrupts so far (`PerCPU::timer_interrupts`).
fn timer_interrupts() -> u64 {
    // SAFETY: the reactor runs only on cores past `per_cpu_init`.
    unsafe { get_cpu_info() }.timer_interrupts.load(Ordering::Relaxed)
}

/// This core's device interrupts so far (`PerCPU::device_irqs`).
fn device_irqs() -> u64 {
    // SAFETY: the reactor runs only on cores past `per_cpu_init`.
    unsafe { get_cpu_info() }.device_irqs.load(Ordering::Relaxed)
}

impl Reactor {
    /// # Safety
    ///
    /// `p` is valid for writes of a `Reactor`, aligned, and never moved or freed afterwards.
    unsafe fn init_in_place(p: *mut Reactor, me: usize) {
        // SAFETY: forwarded from the caller; each field is written once through a raw pointer to it. The executor and
        // the request table are built in place (large), the rest by value.
        unsafe {
            Exec::init_in_place(&mut *ptr::addr_of_mut!((*p).exec).cast::<MaybeUninit<Exec>>(), me);
            ptr::addr_of_mut!((*p).me).write(me);
            let timers = OwnerCell::init_in_place(ptr::addr_of_mut!((*p).timers));
            TimerHeap::init_in_place(&mut *timers.cast::<MaybeUninit<TimerHeap<Waker, TIMERS>>>());
            request::Pending::init_in_place(ptr::addr_of_mut!((*p).requests));
            let deferred = OwnerCell::init_in_place(ptr::addr_of_mut!((*p).deferred));
            let items = ptr::addr_of_mut!((*deferred).items).cast::<(usize, mesh::Message)>();
            for i in 0..DEFERRED {
                items.add(i).write((0, mesh::Message::default()));
            }
            ptr::addr_of_mut!((*deferred).len).write(0);
            next_turn::Paused::init_in_place(ptr::addr_of_mut!((*p).paused));
            ptr::addr_of_mut!((*p).armed).write(Cell::new(None));
            ptr::addr_of_mut!((*p).batching).write(Cell::new(false));
            ptr::addr_of_mut!((*p).doorbells).write([const { Cell::new(0) }; DOORBELL_WORDS]);
            ptr::addr_of_mut!((*p).blocking).write(Cell::new(false));
            ptr::addr_of_mut!((*p).devices).write([const { Cell::new(None) }; DEVICE_SLOTS]);
            ptr::addr_of_mut!((*p).has_device).write(Cell::new(0));
            ptr::addr_of_mut!((*p).device_woke).write(Cell::new(false));
            ptr::addr_of_mut!((*p).polling_device).write(Cell::new(false));
            ptr::addr_of_mut!((*p).holds).write(Cell::new(0));
            // Never 0: `time::wall::init` ran long before any reactor is built.
            ptr::addr_of_mut!((*p).now_ms).write(Cell::new(time::wall::wall_ms()));
        }
    }

    /// The executor, pinned (the reactor never moves).
    #[inline(always)]
    fn exec(&'static self) -> Pin<&'static Exec> {
        Pin::static_ref(&self.exec)
    }

    fn stats(&self) -> &'static Stats {
        &STATS[self.me]
    }

    /// Moves the cached wall-clock time to the monotonic time `now` (a reading of `time::now()`), never back: if the
    /// TSC stepped back the old value stays. Returns the cached time.
    #[inline(always)]
    fn refresh(&self, now: time::Instant) -> u64 {
        let ms = time::wall::wall_ms_at(now).max(self.now_ms.get());
        self.now_ms.set(ms);
        ms
    }

    /// One pass of the run loop.
    fn turn(&'static self, serve_calls: bool) -> Pass {
        // The pass's one clock reading: the cached time of its commands, what its timers are judged by, and what the
        // idle logic measures with. Before the calls, so a call body that ended this core's sleep does not see the
        // time from before the sleep.
        let tsc = time::tsc::read();
        let now = time::at_tsc(tsc);
        self.refresh(now);
        // Calls first, unbatched: a call body may wait for another core it sent to.
        let mut worked = serve_calls && call::serve_pending_here();
        self.batching.set(true);
        // Before the mesh and the tasks: what paused in an earlier pass runs in this one, what pauses in this one waits
        // for the next.
        self.paused.wake_all();
        worked |= self.poll_mesh() != 0;
        worked |= self.expire_timers(now.as_nanos()) != 0;
        worked |= self.exec().run_ready(TASK_BUDGET) != 0;
        // Last: what the tasks queued for the devices goes out in this pass (one flush per pass).
        worked |= self.poll_device();
        self.batching.set(false);
        self.flush_doorbells();
        if self.device_woke.get() {
            self.device_woke.set(false);
            if !worked {
                bump(&self.stats().spurious_wakes, 1);
            }
        }
        Pass { worked, tsc }
    }

    /// Polls this core's devices, if it has any; whether any did anything.
    #[inline(always)]
    fn poll_device(&self) -> bool {
        if self.has_device.get() == 0 {
            return false;
        }
        self.poll_device_now()
    }

    #[inline(never)]
    fn poll_device_now(&self) -> bool {
        // A nested loop (e.g. a `run_on` wait inside a device's `poll`) serves no device: the outer pass is inside it.
        if self.polling_device.get() {
            return false;
        }
        let mut worked = false;
        for slot in &self.devices {
            let Some(mut device) = slot.take() else { continue };
            self.polling_device.set(true);
            worked |= device.poll();
            self.polling_device.set(false);
            slot.set(Some(device));
        }
        bump(&self.stats().device_polls, 1);
        worked
    }

    /// Rings every doorbell marked since the last flush: one fence for all of them (after their publishes), then one
    /// load of each marked core's sleep flag (`exec::publish_fence`).
    #[inline]
    fn flush_doorbells(&self) {
        if self.doorbells.iter().all(|word| word.get() == 0) {
            return;
        }
        exec::publish_fence();
        for (i, word) in self.doorbells.iter().enumerate() {
            let mut bits = word.replace(0);
            while bits != 0 {
                let cpu = i * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if SLEEP.get(cpu).is_some_and(SleepFlag::needs_doorbell_fenced) {
                    send_doorbell(cpu);
                }
            }
        }
    }

    /// Takes one batch from the mesh and dispatches it; returns how many messages. First retries deferred replies;
    /// reads each source only as far as `read_limit` allows.
    fn poll_mesh(&'static self) -> usize {
        if detached() {
            return 0;
        }
        self.flush_deferred();
        let taken = mesh::poll_limited(
            POLL_BATCH,
            |src, waiting| self.read_limit(src, waiting),
            |src, msg| request::dispatch(self, src, msg),
        );
        if taken != 0 {
            bump(&self.stats().messages, taken as u64);
        }
        taken
    }

    /// How many of the `waiting` messages from `src` this pass may take, so that every reply fits the ring back to
    /// `src` or the deferred queue: none while a reply to `src` is deferred (its ring back is full, and the replies to
    /// it stay in order) or the queue is full; otherwise up to the free slots of the ring back, at least one (whose
    /// reply may then be deferred: a peer that stops reading holds at most about one queue entry), and at most the
    /// queue's free room (a handler may also send to `src`, using up that ring's room).
    fn read_limit(&self, src: usize, waiting: usize) -> usize {
        let room = self.deferred.with(|deferred| {
            let held = &deferred.items[..deferred.len];
            if held.iter().any(|&(dst, _)| dst == src) { 0 } else { DEFERRED - deferred.len }
        });
        let wanted = waiting.min(room);
        if wanted == 0 {
            return 0;
        }
        mesh::room_to(src, wanted).unwrap_or(0).clamp(1, wanted)
    }

    /// Sends what it can of the deferred replies (in order per destination).
    fn flush_deferred(&self) {
        self.deferred.with(|deferred| {
            if deferred.len == 0 {
                return;
            }
            let mut kept = 0;
            for i in 0..deferred.len {
                let (dst, msg) = deferred.items[i];
                // A destination whose earlier reply is still waiting keeps the order: don't send past it.
                let blocked = deferred.items[..kept].iter().any(|&(d, _)| d == dst);
                if blocked || mesh::send(dst, msg).is_err() {
                    deferred.items[kept] = (dst, msg);
                    kept += 1;
                }
            }
            deferred.len = kept;
        })
    }

    /// Sends a reply, or defers it if the ring back is full (`read_limit` guarantees room).
    fn send_reply(&self, dst: usize, reply: mesh::Message) {
        self.deferred.with(|deferred| {
            // Behind replies already deferred to `dst`, to keep the order.
            let behind = deferred.items[..deferred.len].iter().any(|&(d, _)| d == dst);
            if !behind {
                match mesh::send(dst, reply) {
                    Ok(()) => return,
                    Err(mesh::SendError::Full(_)) => {}
                    // `dst` sent the request, so it exists and the mesh is up.
                    Err(mesh::SendError::NoSuchCore(_) | mesh::SendError::NotReady(_)) => return,
                }
            }
            let len = deferred.len;
            if let Some(slot) = deferred.items.get_mut(len) {
                *slot = (dst, reply);
                deferred.len += 1;
            } else {
                // Unreachable: `read_limit` takes at most as many messages as there is room for replies.
                debug_assert!(false, "deferred-reply queue overflow on CPU {}", self.me);
            }
        })
    }

    /// Wakes every task whose timer is due at `now` (ns of `time::now()`: the pass's reading); returns how many.
    fn expire_timers(&self, now: u64) -> usize {
        let Some(next) = self.timers.with(|t| t.next_deadline()) else { return 0 };
        if next > now {
            return 0;
        }
        let mut fired = 0;
        loop {
            // The heap is lent only for the pop: `wake` (which only queues a task here) runs outside it.
            let due = self.timers.with(|t| t.pop_due(now));
            let Some(waker) = due else { break };
            waker.wake();
            fired += 1;
        }
        fired
    }

    /// The sleep re-check: whether any input has work (after `SleepFlag::announce`).
    fn has_work(&self, serve_calls: bool) -> bool {
        self.exec.has_work()
            || self.paused.any()
            || (serve_calls && call::pending_here())
            || (!detached() && mesh::has_pending(|src, waiting| self.read_limit(src, waiting)))
            || self.timers.with(|t| t.next_deadline()).is_some_and(|deadline| deadline <= now_ns())
    }

    /// Sleeps until an interrupt unless the re-check finds work (module docs). Interrupts must be enabled. Returns
    /// whether the sleep was called off because the device's deadline had passed: then the caller tries again after
    /// one pass (that pass runs the device's timers) instead of after a fresh idle spin.
    #[must_use]
    fn sleep(&self, serve_calls: bool) -> bool {
        debug_assert!(interrupts::are_enabled(), "the reactor sleeps with interrupts off on CPU {}", self.me);
        // The devices are taken out for the sleep (`arm`, re-check, `disarm`), their hooks run as inside a `poll`
        // (`polling_device`: no `block_on`, no install or removal). Inside a device's own `poll` (a loop nested there)
        // the core keeps polling.
        if self.polling_device.get() {
            return false;
        }
        // Blocks other cores freed to this core's heap go back to their spans (and empty chunks to LLFree), so they are
        // not stuck here while the core sleeps; one load per size class when there are none.
        crate::memory::collect_heap();
        let mut devices: [Option<Box<dyn DevicePoll>>; DEVICE_SLOTS] = [const { None }; DEVICE_SLOTS];
        let any = self.has_device.get() != 0;
        if any {
            for (out, slot) in devices.iter_mut().zip(&self.devices) {
                *out = slot.take();
            }
            self.polling_device.set(true);
        }
        let flag = &SLEEP[self.me];
        // Normally empty (each pass flushes); before the announce, so a peer this core owes a doorbell is not left
        // asleep while this one sleeps too.
        self.flush_doorbells();
        interrupts::disable();
        // First the devices' interrupts, then the announce: both end in a full fence before the re-check, so a frame
        // that lands after it raises the interrupt (pending while interrupts are off; it ends the `hlt`).
        let mut wake_at: Option<u64> = None;
        // In reverse slot order: storage (no interrupt; `Busy` while I/O is in flight) before the network, so a busy
        // storage queue costs no NIC interrupt arm and disarm.
        for i in (0..DEVICE_SLOTS).rev() {
            let Some(d) = devices[i].as_mut() else { continue };
            let not_armed = match d.arm() {
                DeviceSleep::Until(at) => {
                    if let Some(at) = at.map(time::Instant::as_nanos) {
                        wake_at = Some(wake_at.map_or(at, |w| w.min(at)));
                    }
                    None
                }
                DeviceSleep::Busy => Some(&self.stats().calloff_busy),
                // ADR 0003: this device cannot wake the core, so it is polled.
                DeviceSleep::Poll => Some(&self.stats().calloff_cannot_arm),
            };
            if let Some(counter) = not_armed {
                bump(counter, 1);
                // The devices armed before this one suppress their interrupts again.
                devices[i + 1..].iter_mut().flatten().for_each(|d| d.disarm());
                self.put_back(devices);
                interrupts::enable();
                return false;
            }
        }
        flag.announce();
        bump(&self.stats().announced, 1);
        let past = wake_at.is_some_and(|at| at <= now_ns());
        if past || self.has_work(serve_calls) || devices.iter().flatten().any(|d| d.has_pending()) {
            flag.awake();
            devices.iter_mut().flatten().for_each(|d| d.disarm());
            self.put_back(devices);
            interrupts::enable();
            let stats = self.stats();
            bump(if past { &stats.calloff_past_deadline } else { &stats.calloff_work }, 1);
            return past;
        }
        self.arm_timer(wake_at);
        let irqs = device_irqs();
        // `sti; hlt`: an interrupt that arrived since `cli` (a doorbell after the re-check, a device's MSI-X) ends the
        // `hlt` at once.
        interrupts::enable_and_hlt();
        flag.awake();
        bump(&self.stats().halts, 1);
        if any {
            devices.iter_mut().flatten().for_each(|d| d.disarm());
            self.put_back(devices);
            if device_irqs() != irqs {
                bump(&self.stats().device_wakes, 1);
                self.device_woke.set(true);
            }
        }
        false
    }

    /// Puts the devices `sleep` took out back (if it took any).
    #[inline]
    fn put_back(&self, devices: [Option<Box<dyn DevicePoll>>; DEVICE_SLOTS]) {
        if self.has_device.get() == 0 {
            return;
        }
        for (slot, device) in self.devices.iter().zip(devices) {
            if device.is_some() {
                slot.set(device);
            }
        }
        self.polling_device.set(false);
    }

    /// Arms the LAPIC one-shot for the next timer deadline (or a deferred-reply retry, or the device's `wake_at`, ns of
    /// `time::now()`), unless it is already armed for it and has not fired. Interrupts off.
    fn arm_timer(&self, wake_at: Option<u64>) {
        let next = match (self.timers.with(|t| t.next_deadline()), wake_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let retry =
            self.deferred.with(|d| d.len != 0).then(|| now_ns().saturating_add(DEFERRED_RETRY.as_nanos() as u64));
        let deadline = match (next, retry) {
            (Some(a), Some(b)) => a.min(b),
            (Some(d), None) | (None, Some(d)) => d,
            (None, None) => return,
        };
        let fired = timer_interrupts();
        // SAFETY: this core finished `per_cpu_init`; the closures do not re-enter `with_local_apic`; `TIMER_VECTOR`'s
        // handler EOIs.
        let epoch = unsafe { with_local_apic(|lapic| lapic.timer_epoch()) };
        if self.armed.get() == Some(Armed { deadline, fired, epoch }) {
            return;
        }
        let delay = Duration::from_nanos(deadline.saturating_sub(now_ns()));
        // SAFETY: as above.
        let epoch = unsafe {
            with_local_apic(|lapic| {
                lapic.arm_oneshot(TIMER_VECTOR, delay);
                lapic.timer_epoch()
            })
        };
        self.armed.set(Some(Armed { deadline, fired, epoch }));
    }
}

/// What a pass of the run loop ([`Reactor::turn`]) reports.
#[derive(Clone, Copy)]
struct Pass {
    /// It did something.
    worked: bool,
    /// The TSC at its top: the pass's only clock reading.
    tsc: u64,
}

/// The run loop of an AP, forever. Called by `call::serve` once [`ready_here`].
pub(crate) fn run_ap() -> ! {
    let Some(reactor) = local() else { crate::cpu::halt_loop() };
    let mut idle = Idle::new();
    loop {
        if idle.should_sleep(reactor.turn(true), spins_long(reactor.has_device.get())) && reactor.sleep(true) {
            idle.retry_after_one_pass();
        }
    }
}

/// Whether a core with the devices in `mask` (bit per [`DeviceSlot`]) spins [`IDLE_SPIN`] before it sleeps: only with
/// a network device, whose next request it then answers without an interrupt delivery. Storage alone keeps
/// [`IDLE_POLL`]: its queue cannot wake the core anyway, and with I/O in flight it does not let the core sleep at all.
#[inline]
fn spins_long(mask: u8) -> bool {
    mask & DeviceSlot::Net.bit() != 0
}

/// When an idle loop sleeps: after [`IDLE_POLL`] of passes that found nothing ([`IDLE_SPIN`] with a network device,
/// [`spins_long`]). Polling
/// that long keeps the latency of a request that arrives soon after the last one at a few hundred ns instead of a
/// halted vCPU's wakeup (an IPI or MSI, a VM entry: tens of µs under KVM), at the cost of the core for that long after
/// the last work.
struct Idle {
    /// TSC when the passes started finding nothing.
    since: Option<u64>,
    ticks: u64,
    device_ticks: u64,
}

impl Idle {
    fn new() -> Idle {
        Idle { since: None, ticks: time::nanos_to_tsc(IDLE_POLL), device_ticks: time::nanos_to_tsc(IDLE_SPIN) }
    }

    /// After `pass`, which did or did not do anything, on a core with a device or without: whether to sleep now. The
    /// idle period is measured between the tops of passes (`pass.tsc`: no clock reading of its own), so it runs from
    /// the top of the first pass that found nothing to the top of the last.
    #[inline]
    fn should_sleep(&mut self, pass: Pass, device: bool) -> bool {
        if pass.worked {
            self.since = None;
            return false;
        }
        let now = pass.tsc;
        let ticks = if device { self.device_ticks } else { self.ticks };
        match self.since {
            None => {
                self.since = Some(now);
                false
            }
            Some(start) if now.wrapping_sub(start) >= ticks => {
                self.since = None;
                true
            }
            Some(_) => {
                core::hint::spin_loop();
                false
            }
        }
    }

    /// The next pass that finds nothing sleeps at once (a sleep called off for a device deadline already past: the
    /// pass in between runs the device's timers).
    #[inline]
    fn retry_after_one_pass(&mut self) {
        // `now - 0` is past any idle period (the TSC counts from reset; `wrapping_sub` as in `should_sleep`).
        self.since = Some(0);
    }
}

/// Builds every core's reactor. Call once on the BSP after `mesh::init`. Each core allocates its own (`run_on_all`),
/// then the APs leave `call::serve` for the run loop.
pub fn init() -> Result<(), &'static str> {
    if INBOXES.get().is_some() {
        return Err("reactor: already initialized");
    }
    let cpus = cpu_count();
    if cpus > MAX_CPUS {
        return Err("reactor: more cores than MAX_CPUS");
    }
    let mut reactors = alloc::vec![0usize; cpus];
    let mut took_part = 0;
    // On a failure the reactors already built are leaked: boot fails anyway.
    run_on_all(setup, 0, |cpu, reactor| {
        reactors[cpu] = reactor as usize;
        took_part += 1;
    })
    .map_err(|_| "reactor: a core did not run its setup")?;
    if took_part != cpus || reactors.contains(&0) {
        return Err("reactor: a core could not build its reactor");
    }
    INBOXES.call_once(|| {
        reactors
            .iter()
            // SAFETY: each address is a reactor built by `setup`, never freed.
            .map(|&r| unsafe { &*(r as *const Reactor) }.exec.inbox() as *const Inbox<TASKS> as usize)
            .collect()
    });
    // Release: a core that sees `ready` sees its own reactor pointer (it stored it) and `INBOXES`.
    GLOBAL.ready.store(true, Ordering::Release);
    // Wake every AP from `call::serve`'s `hlt`, so it sees `ready` and enters the run loop. Every core also reads the
    // clock into its cached time here: until now `now_ms` was the clock itself on it (no reactor), which is ahead of
    // the value its reactor was built with, and the cached time must not go back.
    run_on_all(
        |_| {
            refresh_now();
            0
        },
        0,
        |_, _| {},
    )
    .map_err(|_| "reactor: an AP did not enter the run loop")?;
    info!(
        "reactor: {cpus} cores, {TASKS} tasks x {TASK_SLOT} B, {TIMERS} timers, {PENDING} requests in flight; {} KiB \
         per core",
        size_of::<Reactor>() / 1024
    );
    Ok(())
}

/// On each core: builds its reactor and stores it in its `PerCPU`. Returns the reactor's address, or 0.
fn setup(_: usize) -> u64 {
    let layout = Layout::new::<Reactor>();
    // SAFETY: `layout` has a nonzero size.
    let p = unsafe { alloc::alloc::alloc(layout) }.cast::<Reactor>();
    if p.is_null() {
        error!("reactor: out of heap (CPU {})", get_cpu_id());
        return 0;
    }
    // SAFETY: a fresh allocation of a `Reactor`'s layout, never freed or moved.
    unsafe { Reactor::init_in_place(p, get_cpu_id()) };
    // SAFETY: `run_on_all` runs this on cores past `per_cpu_init`.
    unsafe { get_cpu_info() }.reactor.set(p);
    p as u64
}

/// This core's cached wall-clock time: milliseconds since the Unix epoch (ADR 0013 "One clock per core"), read once
/// at the top of every reactor pass (and before every poll of a `block_on` future). What commands judge key expiry
/// by: one load, no clock read.
///
/// - Never 0, and never before the wall clock at boot.
/// - Never goes back on a core, the switch from the clock to the cached value included (`reactor::init` refreshes
///   every core as it makes the reactors ready, before anything else runs on them). Across cores it is comparable
///   only as far as their clocks agree (`time::now`); a key is judged by its owner core alone.
/// - Good for the synchronous stretch it was read in: everything in one pass sees the same value, the next pass may
///   see a later one (so may a nested pass: a `block_on` in a call body this core serves while a task of it waits in
///   `run_on`). A task reads it again after every `await`; a decision made from it has no `await` and no `run_on`
///   between the read and the decision.
/// - Stale, never ahead, where no pass has run for a while: code the boot CPU runs outside `block_on`, a `run_on`
///   body that waits for another core. Such code (and tests) can call [`refresh_now`] first.
///
/// Before `reactor::init` (no reactor on this core) it is the wall clock itself (`time::wall::wall_ms`).
#[inline]
pub fn now_ms() -> u64 {
    match local() {
        Some(reactor) => reactor.now_ms.get(),
        None => time::wall::wall_ms(),
    }
}

/// Reads the clock into this core's cached time ([`now_ms`]) outside the reactor's own refreshes, and returns it. Not
/// for the hot path (the pass already did it), and not between a command's read of the time and its decision.
pub(crate) fn refresh_now() -> u64 {
    match local() {
        Some(reactor) => reactor.refresh(time::now()),
        None => time::wall::wall_ms(),
    }
}

/// Why [`spawn`] refused a future; each variant hands it back.
#[derive(Debug, PartialEq, Eq)]
pub enum SpawnError<F> {
    /// The reactor is not up yet (before `reactor::init`).
    NotReady(F),
    /// Every task slot of this core is taken: retry after a task completed.
    Full(F),
    /// The future is larger than [`TASK_SLOT`] or over-aligned: it never fits.
    TooBig(F),
}

impl<F> SpawnError<F> {
    pub fn into_inner(self) -> F {
        match self {
            SpawnError::NotReady(f) | SpawnError::Full(f) | SpawnError::TooBig(f) => f,
        }
    }
}

/// Spawns `future` on this core's executor (no allocation). It first runs in the next pass of this core's loop (on
/// the BSP: inside `block_on`).
pub fn spawn<F: Future<Output = ()> + 'static>(future: F) -> Result<TaskId, SpawnError<F>> {
    let Some(reactor) = local() else { return Err(SpawnError::NotReady(future)) };
    reactor.exec().spawn(future).map_err(|e| match e {
        exec::SpawnError::Full(f) => SpawnError::Full(f),
        exec::SpawnError::TooBig(f) => SpawnError::TooBig(f),
    })
}

/// Why [`spawn_on`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnOnError {
    /// The control call to that core failed (no such core, the BSP, busy, timed out, ...).
    Call(CallError),
    /// That core's reactor is not up.
    NotReady,
    /// That core's task table is full.
    Full,
    /// The future does not fit a task slot.
    TooBig,
}

/// Control plane: runs `make(arg)` on core `cpu` (through `run_on`) and spawns the future it returns there. Returns
/// once it is spawned (it then runs in that core's loop). Allocates a small job record; not for the hot path.
pub fn spawn_on<F: Future<Output = ()> + 'static>(
    cpu: usize,
    make: fn(usize) -> F,
    arg: usize,
) -> Result<(), SpawnOnError> {
    struct Job<F> {
        make: fn(usize) -> F,
        arg: usize,
    }
    fn run<F: Future<Output = ()> + 'static>(job: usize) -> u64 {
        // SAFETY: `job` came from `Box::into_raw` in `spawn_on`, and this call (run once) owns it.
        let job = unsafe { alloc::boxed::Box::from_raw(job as *mut Job<F>) };
        match spawn((job.make)(job.arg)) {
            Ok(_) => 0,
            Err(SpawnError::NotReady(_)) => 1,
            Err(SpawnError::Full(_)) => 2,
            Err(SpawnError::TooBig(_)) => 3,
        }
    }
    let job = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Job { make, arg }));
    match run_on(cpu, run::<F>, job as usize) {
        Ok(0) => Ok(()),
        Ok(1) => Err(SpawnOnError::NotReady),
        Ok(2) => Err(SpawnOnError::Full),
        Ok(_) => Err(SpawnOnError::TooBig),
        Err(e) => {
            // Every error but a timeout means the call never ran, so the job is still ours; after a timeout the target
            // may still run it (and free it), so it is leaked here.
            if !matches!(e, CallError::Timeout(_)) {
                // SAFETY: from `Box::into_raw` above, and no core took it.
                drop(unsafe { alloc::boxed::Box::from_raw(job) });
            }
            Err(SpawnOnError::Call(e))
        }
    }
}

/// Runs this core's loop until `future` completes, polling `future` itself (in place, not in a task slot, so it may
/// borrow and be any size) whenever it is woken. On the BSP this is how its executor runs at all; on an AP it may be
/// used inside a `run_on` call (the AP's loop is paused meanwhile; this loop serves calls too).
///
/// # Panics
///
/// Before `reactor::init`, from inside a task's poll, a message handler, a device poll or another `block_on` on this
/// core, or with interrupts disabled (debug builds, when it would sleep).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let reactor = local().expect("reactor::block_on before reactor::init");
    assert!(!reactor.exec.is_running(), "reactor::block_on from inside a task on CPU {}", reactor.me);
    assert!(
        !mesh::polling_here(),
        "reactor::block_on from inside a mesh poll callback (a message handler) on CPU {}",
        reactor.me
    );
    // A device's `poll` runs inside this core's loop with the device taken out: a loop nested there could never sleep
    // (the core still counts as polling a device) yet polls no device, so it spins (for ever on an AP).
    assert!(!reactor.polling_device.get(), "reactor::block_on from inside a device poll on CPU {}", reactor.me);
    assert!(!reactor.blocking.replace(true), "nested reactor::block_on on CPU {}", reactor.me);
    let serve_calls = call::is_online(reactor.me);
    let mut future = pin!(future);
    let waker = reactor.exec.root_waker();
    let mut cx = Context::from_waker(&waker);
    // A stale root wake from an earlier `block_on` costs at most one extra poll; clear it anyway.
    reactor.exec.take_root_wake();
    let mut idle = Idle::new();
    let output = loop {
        // The future runs outside a pass: its first poll before any, a later one right after a sleep that a remote
        // wake of it ended. It gets a fresh cached time each time.
        reactor.refresh(time::now());
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            finish_holds(reactor, serve_calls);
            break output;
        }
        loop {
            let pass = reactor.turn(serve_calls);
            if reactor.exec.take_root_wake() {
                break;
            }
            if idle.should_sleep(pass, spins_long(reactor.has_device.get())) {
                if reactor.sleep(serve_calls) {
                    idle.retry_after_one_pass();
                }
                if reactor.exec.take_root_wake() {
                    break;
                }
            }
        }
    };
    reactor.blocking.set(false);
    output
}

/// Most time the BSP's `block_on` keeps running its loop after its future completed, for [`LoopHold`]s: well below
/// `CALL_TIMEOUT` (a joined flush completes within two device flushes, milliseconds).
const HOLD_LIMIT: Duration = Duration::from_secs(2);

const _: () = assert!(
    HOLD_LIMIT.as_nanos() * 2 <= call::CALL_TIMEOUT.as_nanos(),
    "reactor: HOLD_LIMIT must stay well below CALL_TIMEOUT"
);

/// Keeps a core's `block_on` from returning while a task of this core holds something other cores wait on (in the
/// kernel: a shared flush it joined, `nvme::group`; the flush completes only when this core polls its queue). On an AP
/// the run loop polls tasks all the time; on the BSP, whose tasks run only inside `block_on`, a `block_on` that
/// returned with such a task still pending would stall the other cores until the BSP's next `block_on` (or for good,
/// if the BSP then waits for one of them in a `run_on`). Counted on every core, honoured only by the BSP's `block_on`
/// (`finish_holds`). Not `Send`: dropped on the core that took it.
pub struct LoopHold {
    reactor: Option<&'static Reactor>,
    _core: core::marker::PhantomData<*const ()>,
}

impl LoopHold {
    /// Takes a hold on this core's loop (nothing before `reactor::init`).
    pub fn new() -> LoopHold {
        let reactor = local();
        if let Some(r) = reactor {
            r.holds.set(r.holds.get() + 1);
        }
        LoopHold { reactor, _core: core::marker::PhantomData }
    }
}

impl Default for LoopHold {
    fn default() -> LoopHold {
        LoopHold::new()
    }
}

impl Drop for LoopHold {
    fn drop(&mut self) {
        if let Some(r) = self.reactor {
            r.holds.set(r.holds.get() - 1);
        }
    }
}

/// `block_on`'s future completed: on the BSP, runs the loop on while a [`LoopHold`] is live (at most [`HOLD_LIMIT`]).
/// Only the BSP: an AP's run loop polls its tasks anyway once the `run_on` handler that called `block_on` returns, and
/// holding there could make the handler outlast its caller's `CALL_TIMEOUT`, or wait in a cycle (AP X in a `run_on` to
/// Y, not polling, while Y's handler waits on a flush X leads). CPU index 0 is the BSP.
fn finish_holds(reactor: &'static Reactor, serve_calls: bool) {
    if reactor.me != 0 || reactor.holds.get() == 0 {
        return;
    }
    let deadline = time::now() + HOLD_LIMIT;
    while reactor.holds.get() > 0 {
        if time::now() >= deadline {
            error!(
                "reactor: CPU {}: block_on returns with {} loop holds live: other cores wait on this core's flush",
                reactor.me,
                reactor.holds.get()
            );
            #[cfg(any(test, debug_assertions))]
            panic!("reactor: block_on outlasted HOLD_LIMIT with a loop hold live");
            #[cfg(not(any(test, debug_assertions)))]
            return;
        }
        reactor.turn(serve_calls);
        core::hint::spin_loop();
    }
}

/// A device a core polls on every pass of its reactor loop (ADR 0003: NICs and disks are polled, not interrupt
/// driven): installed with [`set_device_poll`] in its [`DeviceSlot`] on the core that owns the device. While the core
/// has work, or found none for less than [`IDLE_SPIN`], it polls; then it sleeps only if every device can wake it
/// (ADR 0009: `arm`, the re-check `has_pending`, `disarm` after the sleep). A device that keeps the defaults keeps its
/// core busy-polling. Other cores are unaffected.
pub trait DevicePoll {
    /// One bounded pass over the device (a fixed budget of work, so the loop's other inputs are not starved);
    /// whether it did anything. Runs inside the pass's batched part (after the tasks), never from an interrupt.
    fn poll(&mut self) -> bool;

    /// The core is about to sleep (interrupts off, after passes that found nothing): enable the device's interrupt to
    /// this core (`DEVICE_VECTOR`) and end with a full fence, so `has_pending` after it and the device's own check
    /// cannot both miss new work. Returns [`DeviceSleep::Poll`] (and changes nothing) if the device cannot wake the
    /// core, [`DeviceSleep::Busy`] if it has work for its next pass. Not from an interrupt handler.
    fn arm(&mut self) -> DeviceSleep {
        DeviceSleep::Poll
    }

    /// The sleep re-check, after `arm` returned `Until`: whether work for `poll` already arrived.
    fn has_pending(&self) -> bool {
        false
    }

    /// The sleep is over (or was called off): suppress the device's interrupt again (`poll` runs next).
    fn disarm(&mut self) {}
}

/// The device polls a core can have, one of each kind (a fixed set: the loop's pass and the sleep walk an array, no
/// allocation). Polled in this order, armed for a sleep in the reverse one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSlot {
    /// The network: a NIC queue pair with its stack and servers (`net::Served`).
    Net = 0,
    /// Block storage: this core's NVMe I/O queue pair (`drivers::nvme::io`).
    Storage = 1,
}

impl DeviceSlot {
    /// The slot's bit in a reactor's device mask.
    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// Number of [`DeviceSlot`]s.
pub const DEVICE_SLOTS: usize = 2;

/// What [`DevicePoll::arm`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSleep {
    /// The device cannot wake this core: the core keeps polling it.
    Poll,
    /// The device has work for its next pass (not armed): no sleep now.
    Busy,
    /// The device's interrupt is armed; `poll` must run again by this moment even without input (the device's own
    /// timers; `None`: only on input). A moment already past calls the sleep off.
    Until(Option<time::Instant>),
}

/// Why [`set_device_poll`] or [`take_device_poll`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevicePollError {
    /// The reactor is not up yet (before `reactor::init`).
    NotReady,
    /// This core already polls a device in that slot (one per slot: take it first).
    Occupied,
    /// Called from inside the device's own `poll` (a pass cannot change its device while it runs).
    InPoll,
    /// `take_device_poll`: this core polls no device in that slot.
    NoDevice,
}

/// A device [`set_device_poll`] refused, handed back with the reason.
pub struct DevicePollRefused {
    pub error: DevicePollError,
    pub device: Box<dyn DevicePoll>,
}

impl core::fmt::Debug for DevicePollRefused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DevicePollRefused").field("error", &self.error).finish_non_exhaustive()
    }
}

/// Makes this core's reactor poll `device` (in `slot`) once per pass, after its tasks, and sleep only through its
/// [`DevicePoll::arm`], until it is taken back ([`take_device_poll`]). Call on the core that owns the device (control
/// path: the box is the only allocation, made by the caller). On the BSP it runs while the BSP is inside `block_on`.
pub fn set_device_poll(slot: DeviceSlot, device: Box<dyn DevicePoll>) -> Result<(), DevicePollRefused> {
    let Some(reactor) = local() else { return Err(DevicePollRefused { error: DevicePollError::NotReady, device }) };
    if reactor.polling_device.get() {
        return Err(DevicePollRefused { error: DevicePollError::InPoll, device });
    }
    let bit = slot.bit();
    if reactor.has_device.get() & bit != 0 {
        return Err(DevicePollRefused { error: DevicePollError::Occupied, device });
    }
    reactor.devices[slot as usize].set(Some(device));
    reactor.has_device.set(reactor.has_device.get() | bit);
    Ok(())
}

/// Removes this core's device in `slot` from its loop and returns it; without devices the core sleeps again when
/// idle.
pub fn take_device_poll(slot: DeviceSlot) -> Result<Box<dyn DevicePoll>, DevicePollError> {
    let reactor = local().ok_or(DevicePollError::NotReady)?;
    if reactor.polling_device.get() {
        return Err(DevicePollError::InPoll);
    }
    let device = reactor.devices[slot as usize].take().ok_or(DevicePollError::NoDevice)?;
    reactor.has_device.set(reactor.has_device.get() & !slot.bit());
    Ok(device)
}

/// Whether this core's loop polls a device in `slot` (false before `init`).
pub fn polls_device(slot: DeviceSlot) -> bool {
    local().is_some_and(|r| r.has_device.get() & slot.bit() != 0)
}

/// Passes in which core `cpu` polled its device.
pub fn device_polls(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.device_polls.load(Ordering::Relaxed))
}

/// Times core `cpu`'s sleep was ended by its device's interrupt.
pub fn device_wakes(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.device_wakes.load(Ordering::Relaxed))
}

/// Device wakes of core `cpu` whose next pass found nothing to do.
pub fn spurious_wakes(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.spurious_wakes.load(Ordering::Relaxed))
}

/// Sleeps a core called off after its idle period, by reason (each a count since boot).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleepCallOffs {
    /// The device had work for its next pass ([`DeviceSleep::Busy`]).
    pub busy: u64,
    /// The device could not arm its interrupt ([`DeviceSleep::Poll`]: the core keeps polling).
    pub cannot_arm: u64,
    /// The re-check after the announce found work (tasks, calls, mesh messages, a due timer, the device's input).
    pub work: u64,
    /// The device's deadline had already passed (the sleep is tried again after one pass).
    pub past_deadline: u64,
}

/// Core `cpu`'s sleeps called off, by reason.
pub fn sleep_calloffs(cpu: usize) -> SleepCallOffs {
    STATS.get(cpu).map_or(SleepCallOffs::default(), |s| SleepCallOffs {
        busy: s.calloff_busy.load(Ordering::Relaxed),
        cannot_arm: s.calloff_cannot_arm.load(Ordering::Relaxed),
        work: s.calloff_work.load(Ordering::Relaxed),
        past_deadline: s.calloff_past_deadline.load(Ordering::Relaxed),
    })
}

/// Diagnostics and tests: stops every reactor from polling the mesh until the guard is dropped, so code that uses
/// `mesh::send`/`poll` directly (the mesh's own tests) sees every message. Call on the BSP; returns once every AP has
/// finished the mesh poll it may have been in (a no-op call to every AP). Reactors still run tasks, timers and calls.
#[doc(hidden)]
pub fn detach_mesh() -> MeshDetached {
    GLOBAL.detached.fetch_add(1, Ordering::SeqCst);
    // An AP serves calls only between passes of its loop (never inside `mesh::poll`), and the call's acquire of the
    // request orders the flag before its next pass.
    let _ = run_on_all(|_| 0, 0, |_, _| {});
    MeshDetached(())
}

/// Guard of [`detach_mesh`].
#[doc(hidden)]
pub struct MeshDetached(());

impl Drop for MeshDetached {
    fn drop(&mut self) {
        GLOBAL.detached.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Times core `cpu`'s run loop came back from `hlt`.
pub fn halts(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.halts.load(Ordering::Relaxed))
}

/// Whether core `cpu` announced a sleep that has not ended (a snapshot).
pub fn is_sleeping(cpu: usize) -> bool {
    SLEEP.get(cpu).is_some_and(SleepFlag::is_sleeping)
}

/// One-way messages core `cpu` dropped because no handler knows their kind.
pub fn unknown_kinds(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.unknown_kinds.load(Ordering::Relaxed))
}

/// Replies core `cpu` received that matched no waiting request.
pub fn stale_replies(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.stale_replies.load(Ordering::Relaxed))
}

/// Requests core `cpu` answered.
pub fn requests_served(cpu: usize) -> u64 {
    STATS.get(cpu).map_or(0, |s| s.served.load(Ordering::Relaxed))
}

/// This core's tasks spawned and not completed (0 before `init`).
pub fn live_tasks() -> usize {
    local().map_or(0, |r| r.exec.live())
}

/// This core's requests in flight (0 before `init`).
pub fn requests_in_flight() -> usize {
    local().map_or(0, |r| r.requests.in_flight())
}

/// This core's armed timers (0 before `init`).
pub fn timers_armed() -> usize {
    local().map_or(0, |r| r.timers.with(|t| t.len()))
}
