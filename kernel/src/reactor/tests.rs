//! In-QEMU tests of the reactor (`-smp 4`): task order and wakes on every core, cross-core requests (one, many from
//! every core to every other, timeouts, errors), sleeping and doorbells, timers, the task table's limits, no
//! allocation on the request path, and measurements (logged).
//!
//! Most tests run their core's loop with `block_on`, on the BSP directly and on APs inside a `run_on` call. Probe
//! futures use `Rc` (they never leave their core). Tests leave no task, timer or request behind (checked where cheap).

use alloc::{rc::Rc, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    future::{Future, pending, poll_fn},
    pin::{Pin, pin},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

use super::{
    DevicePoll, DevicePollError, DeviceSleep, DeviceSlot, Elapsed, IDLE_SPIN, RequestError, SpawnError, SpawnOnError,
    TASK_SLOT, TASKS, block_on, device_polls, device_wakes, halts, is_sleeping, kinds, live_tasks, next_turn, now_ms,
    polls_device, refresh_now, request, requests_in_flight, requests_served, set_device_poll, sleep, sleep_calloffs,
    sleep_until, spawn, spawn_on, spurious_wakes, stale_replies, take_device_poll, timeout, timers_armed,
};
use crate::{
    cpu::{
        apic_id_of, cpu_count, get_cpu_id,
        idt::{DEVICE_VECTOR, TIMER_VECTOR},
        per_cpu::{get_cpu_info, with_local_apic},
        smp::{
            barrier::SpinBarrier,
            call::{CallError, MAX_CPUS, run_on, run_on_all},
        },
    },
    memory::heap_allocations,
    mesh::{self, Message},
    time::{
        self, Duration,
        wall::{wall_ms, wall_ms_at},
    },
};

fn cores() -> usize {
    let n = cpu_count();
    // xtask runs QEMU with -smp 4: at least one AP, so these tests are not vacuous.
    assert!(n >= 2, "no APs");
    n
}

/// Spins until `done()` or `timeout`; returns `done()`.
fn spin_until(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = time::now() + timeout;
    while !done() {
        if time::now() > deadline {
            return done();
        }
        core::hint::spin_loop();
    }
    true
}

fn ns(d: Duration) -> u64 {
    d.as_nanos() as u64
}

fn ticks_to_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(time::tsc_hz().max(1))) as u64
}

// ---------------------------------------------------------------------------------------------------------------------
// Test handlers (in `request::HANDLERS` under `cfg(test)`)

/// `kinds::TEST_SILENT`: never replies.
pub(super) fn silent(_: usize, _: &Message) -> crate::reactor::Reply {
    crate::reactor::Reply::None
}

#[repr(C, align(128))]
struct NoteLog {
    count: AtomicU64,
    /// `time::now()` in ns at the last note.
    at: AtomicU64,
}

static NOTES: [NoteLog; MAX_CPUS] = [const { NoteLog { count: AtomicU64::new(0), at: AtomicU64::new(0) } }; MAX_CPUS];

/// `kinds::TEST_NOTE`: one-way; counts the note on the receiving core and records when it ran.
pub(super) fn note(_: usize, _: &Message) -> crate::reactor::Reply {
    let log = &NOTES[get_cpu_id()];
    log.at.store(time::now().as_nanos(), Ordering::Relaxed);
    log.count.fetch_add(1, Ordering::Release);
    crate::reactor::Reply::None
}

fn notes(cpu: usize) -> u64 {
    NOTES[cpu].count.load(Ordering::Acquire)
}

fn note_message() -> Message {
    Message::new(kinds::TEST_NOTE, 0)
}

/// `PerCPU::wake_ipis` of this core.
fn wake_ipis_here(_: usize) -> u64 {
    // SAFETY: tests run on cores past `per_cpu_init`.
    unsafe { get_cpu_info() }.wake_ipis.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------------------------------------
// Helper futures

/// Completes on its second poll, waking itself in between (one more pass of the loop).
fn yield_now() -> impl Future<Output = ()> {
    let mut yielded = false;
    poll_fn(move |cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
}

/// A count of outstanding tasks; `wait` completes when it reaches 0.
struct Countdown {
    left: Cell<usize>,
    waker: Cell<Option<Waker>>,
}

impl Countdown {
    fn new(n: usize) -> Rc<Countdown> {
        Rc::new(Countdown { left: Cell::new(n), waker: Cell::new(None) })
    }

    fn done(&self) {
        self.left.set(self.left.get() - 1);
        if self.left.get() == 0
            && let Some(w) = self.waker.take()
        {
            w.wake();
        }
    }

    fn wait(self: &Rc<Self>) -> impl Future<Output = ()> + use<> {
        let this = self.clone();
        poll_fn(move |cx| {
            if this.left.get() == 0 {
                Poll::Ready(())
            } else {
                this.waker.set(Some(cx.waker().clone()));
                Poll::Pending
            }
        })
    }
}

/// Logs each poll, keeps its latest waker, completes on poll `polls` or once `finish` is set; wakes itself during its
/// first poll if `self_wake` (twice: it must still be polled only once more).
struct Probe {
    id: u32,
    polls: u32,
    polled: u32,
    self_wake: bool,
    finish: Rc<Cell<bool>>,
    log: Rc<RefCell<Vec<u32>>>,
    waker: Rc<RefCell<Option<Waker>>>,
    done: Rc<Countdown>,
}

impl Future for Probe {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        self.polled += 1;
        self.log.borrow_mut().push(self.id);
        *self.waker.borrow_mut() = Some(cx.waker().clone());
        if self.polled >= self.polls || self.finish.get() {
            self.done.done();
            return Poll::Ready(());
        }
        if self.self_wake && self.polled == 1 {
            cx.waker().wake_by_ref();
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Order and wakes

/// On the calling core: FIFO polls in spawn order, then in wake order; a task woken (twice) during its own poll is
/// polled exactly once more; a stale waker of a completed task does not poll the slot's next task. Returns 1.
fn order_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let base = live_tasks();
    let finish = Rc::new(Cell::new(false));
    let log: Rc<RefCell<Vec<u32>>> = Rc::default();
    let wakers: Vec<Rc<RefCell<Option<Waker>>>> = (0..6).map(|_| Rc::default()).collect();
    let done = Countdown::new(6);
    let probe = |id: u32, polls: u32, self_wake: bool| Probe {
        id,
        polls,
        polled: 0,
        self_wake,
        finish: finish.clone(),
        log: log.clone(),
        waker: wakers[id as usize].clone(),
        done: done.clone(),
    };
    let take = || core::mem::take(&mut *log.borrow_mut());
    for id in 0..3 {
        assert!(spawn(probe(id, u32::MAX, false)).is_ok());
    }
    block_on(yield_now());
    assert_eq!(take(), [0, 1, 2], "CPU {me}: first polls not in spawn order");
    for id in [2, 0, 1] {
        wakers[id].borrow().as_ref().expect("polled").wake_by_ref();
    }
    block_on(yield_now());
    assert_eq!(take(), [2, 0, 1], "CPU {me}: polls not in wake order");

    // Probe 3 wakes itself twice in its first poll; it completes on its third poll, which only a further wake gives.
    assert!(spawn(probe(3, 3, true)).is_ok());
    block_on(sleep(Duration::from_millis(2)));
    assert_eq!(take(), [3, 3], "CPU {me}: a task woken during its poll was not polled exactly once more");

    // Probe 4 completes on its first poll; probe 5 takes its slot (the free list is LIFO); 4's waker is then stale.
    let four = spawn(probe(4, 1, false)).unwrap_or_else(|_| panic!("spawn failed"));
    block_on(yield_now());
    assert_eq!(take(), [4]);
    let five = spawn(probe(5, u32::MAX, false)).unwrap_or_else(|_| panic!("spawn failed"));
    assert_eq!(five.index, four.index, "CPU {me}: the freed slot was not reused");
    assert_eq!(five.generation, four.generation + 1);
    block_on(yield_now());
    assert_eq!(take(), [5]);
    wakers[4].borrow().as_ref().expect("polled").wake_by_ref();
    block_on(sleep(Duration::from_millis(1)));
    assert_eq!(take(), [], "CPU {me}: a stale waker polled the slot's next task");

    // Finish everything: 0, 1, 2, 3 and 5 are pending.
    finish.set(true);
    for id in [0, 1, 2, 3, 5] {
        wakers[id].borrow().as_ref().expect("polled").wake_by_ref();
    }
    block_on(done.wait());
    assert_eq!(live_tasks(), base, "CPU {me}: tasks left behind");
    1
}

#[test_case]
fn tasks_run_in_fifo_order_and_stale_wakers_are_no_ops_on_every_core() {
    let mut took_part = 0;
    run_on_all(order_here, 0, |_, one| took_part += one).expect("run_on_all failed");
    assert_eq!(took_part as usize, cores(), "not every core ran the test");
}

#[test_case]
fn spawn_on_starts_a_task_on_another_core() {
    static RAN_ON: AtomicU64 = AtomicU64::new(u64::MAX);
    async fn make(arg: usize) {
        RAN_ON.store(get_cpu_id() as u64 * 100 + arg as u64, Ordering::Release)
    }
    for cpu in 1..cores() {
        RAN_ON.store(u64::MAX, Ordering::Release);
        assert_eq!(spawn_on(cpu, make, 7), Ok(()));
        assert!(spin_until(Duration::from_secs(1), || RAN_ON.load(Ordering::Acquire) != u64::MAX), "never ran");
        assert_eq!(RAN_ON.load(Ordering::Acquire), cpu as u64 * 100 + 7);
    }
    // On the BSP it runs in the next `block_on`.
    RAN_ON.store(u64::MAX, Ordering::Release);
    assert_eq!(spawn_on(0, make, 3), Ok(()));
    assert_eq!(RAN_ON.load(Ordering::Acquire), u64::MAX, "a BSP task ran outside block_on");
    block_on(yield_now());
    assert_eq!(RAN_ON.load(Ordering::Acquire), 3);
    let n = cores();
    assert_eq!(spawn_on(n, make, 0), Err(SpawnOnError::Call(CallError::NoSuchCpu(n))));
}

// ---------------------------------------------------------------------------------------------------------------------
// The task table

/// On the calling core: spawns until the table is full (no allocation, `Full` hands the future back), refuses a
/// future larger than a slot, then lets every task complete and checks the slots are free again. Returns the number
/// of tasks it fit.
fn fill_table_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let base = live_tasks();
    let release = Rc::new(Cell::new(false));
    let make = || {
        let release = release.clone();
        async move {
            while !release.get() {
                yield_now().await;
            }
        }
    };
    let before = heap_allocations(me);
    let mut spawned = 0;
    loop {
        match spawn(make()) {
            Ok(_) => spawned += 1,
            Err(SpawnError::Full(f)) => {
                drop(f);
                break;
            }
            Err(_) => panic!("CPU {me}: unexpected spawn error"),
        }
    }
    let big = [7u8; TASK_SLOT];
    let refused = spawn(async move {
        core::hint::black_box(&big);
    });
    assert!(matches!(refused, Err(SpawnError::TooBig(_))), "CPU {me}: a future larger than a slot was spawned");
    drop(refused);
    assert_eq!(heap_allocations(me), before, "CPU {me}: spawning (or refusing) allocated");
    assert_eq!(spawned + base, TASKS, "CPU {me}: the table took {spawned} tasks with {base} already live");
    assert_eq!(live_tasks(), TASKS);
    release.set(true);
    block_on(async {
        while live_tasks() > base {
            sleep(Duration::from_micros(100)).await;
        }
    });
    assert_eq!(live_tasks(), base, "CPU {me}: completed tasks did not free their slots");
    // And the slots are usable again.
    let again = spawn(make()).is_ok();
    block_on(yield_now());
    block_on(yield_now());
    assert!(again);
    assert_eq!(live_tasks(), base);
    spawned as u64
}

#[test_case]
fn a_full_task_table_refuses_spawns_without_allocating_and_completed_tasks_free_slots() {
    assert!(run_on(1, fill_table_here, 0).expect("call failed") > 0);
    assert!(fill_table_here(0) > 0);
}

// ---------------------------------------------------------------------------------------------------------------------
// Requests

fn echo_message(a: u64, b: u64) -> Message {
    Message { kind: kinds::ECHO, flags: 0, tag: 0, payload: [a, b, a ^ b, 3, 4, 0] }
}

fn check_echo(reply: &Message, a: u64, b: u64, from: usize) {
    assert_eq!(reply.kind, kinds::ECHO);
    assert_eq!(reply.payload[..5], [a, b, a ^ b, 3, 4], "reply payload");
    assert_eq!(reply.payload[5], from as u64, "reply from the wrong core");
    assert!(reply.flags & super::FLAG_REPLY != 0);
}

#[test_case]
fn a_request_gets_its_reply_from_another_core() {
    let reply = block_on(request(1, echo_message(11, 22))).expect("request failed");
    check_echo(&reply, 11, 22, 1);
    if cores() >= 3 {
        fn ap_to_ap(_: usize) -> u64 {
            let reply = block_on(request(2, echo_message(5, 6))).expect("request failed");
            check_echo(&reply, 5, 6, 2);
            1
        }
        assert_eq!(run_on(1, ap_to_ap, 0), Ok(1));
    }
    assert_eq!(requests_in_flight(), 0);
}

#[test_case]
fn requests_to_a_missing_core_or_an_unknown_kind_fail() {
    let n = cores();
    assert_eq!(block_on(request(0, echo_message(1, 2))), Err(RequestError::NoSuchCore), "a request to itself");
    assert_eq!(block_on(request(n, echo_message(1, 2))), Err(RequestError::NoSuchCore));
    assert_eq!(block_on(request(1, Message::new(kinds::COUNT as u32 - 1, 0))), Err(RequestError::NoHandler));
    assert_eq!(block_on(request(1, Message::new(u32::MAX, 0))), Err(RequestError::NoHandler));
    assert_eq!(requests_in_flight(), 0, "a failed request kept its entry");
}

#[test_case]
fn a_request_nobody_answers_times_out_and_its_late_reply_is_dropped() {
    let start = time::now();
    let silent = block_on(timeout(Duration::from_millis(20), request(1, Message::new(kinds::TEST_SILENT, 0))));
    assert_eq!(silent, Err(Elapsed));
    assert!(time::now() - start >= Duration::from_millis(20), "the timeout fired early");
    assert_eq!(requests_in_flight(), 0, "a timed-out request kept its entry");
    assert_eq!(timers_armed(), 0, "a timeout left its timer armed");

    // CPU 1 asks the BSP, which is not running its loop (it is spinning in this test): no answer in time.
    fn ask_the_bsp(_: usize) -> u64 {
        let r = block_on(timeout(Duration::from_millis(20), request(0, echo_message(1, 1))));
        assert_eq!(r, Err(Elapsed), "the BSP answered outside block_on");
        // Abandoned, not freed: its answer is still to come (`request` module docs, "Reply room").
        assert_eq!(requests_in_flight(), 1, "a timed-out request freed its entry before its answer came");
        stale_replies(1)
    }
    let stale_before = run_on(1, ask_the_bsp, 0).expect("call failed");
    // Now the BSP runs its loop: it answers the old request, and CPU 1 drops the late reply as stale.
    block_on(async {
        let deadline = time::now() + Duration::from_secs(2);
        while stale_replies(1) == stale_before && time::now() < deadline {
            sleep(Duration::from_micros(200)).await;
        }
    });
    assert_eq!(stale_replies(1), stale_before + 1, "the late reply was not dropped as stale on CPU 1");
    assert_eq!(run_on(1, in_flight_here, 0), Ok(0), "the late reply did not free the abandoned entry");
}

static STORM_BARRIER: SpinBarrier = SpinBarrier::new();
static STORM_DONE: AtomicUsize = AtomicUsize::new(0);
static STORM_ROUND: AtomicUsize = AtomicUsize::new(0);

/// Requests per (source, destination) pair and tasks per destination in `storm_here`: `arg = per_pair | tasks << 32`.
fn storm_arg(per_pair: usize, tasks: usize) -> usize {
    per_pair | tasks << 32
}

/// On every core at once (`run_on_all`): `tasks` tasks per other core, together `per_pair` sequential echo requests
/// to it, each checked (payload = (source, destination, task, sequence), reply from the right core). The core then
/// keeps its loop running until every core is done (so the others' requests to it are answered). Checks that every
/// reply arrived, that this core answered exactly the requests sent to it, and that the request phase allocated
/// nothing on this core. Returns the number of replies.
fn storm_here(arg: usize) -> u64 {
    let (per_pair, tasks) = (arg & 0xFFFF_FFFF, arg >> 32);
    let me = get_cpu_id();
    let n = cpu_count();
    let round = STORM_ROUND.load(Ordering::Acquire);
    let replies = Rc::new(Cell::new(0u64));
    let done = Countdown::new((n - 1) * tasks);
    let served_before = requests_served(me);
    assert!(STORM_BARRIER.wait(n, Duration::from_secs(2)), "CPU {me}: the other cores never arrived");
    let allocations_before = heap_allocations(me);
    block_on(async {
        for dst in (0..n).filter(|&d| d != me) {
            for task in 0..tasks {
                let (replies, done) = (replies.clone(), done.clone());
                let worker = async move {
                    let mut seq = task as u64;
                    while seq < per_pair as u64 {
                        let id = (me as u64) << 48 | (dst as u64) << 32 | seq;
                        let msg =
                            Message { kind: kinds::ECHO, flags: 0, tag: 0, payload: [id, !id, task as u64, 0, 0, 0] };
                        let reply = request(dst, msg).await.unwrap_or_else(|e| panic!("CPU {me} -> {dst}: {e:?}"));
                        assert_eq!(reply.payload[..3], [id, !id, task as u64], "CPU {me}: reply to the wrong request");
                        assert_eq!(reply.payload[5], dst as u64, "CPU {me}: reply from the wrong core");
                        replies.set(replies.get() + 1);
                        seq += tasks as u64;
                    }
                    done.done();
                };
                if spawn(worker).is_err() {
                    panic!("CPU {me}: spawn failed");
                }
            }
        }
        done.wait().await;
        STORM_DONE.fetch_add(1, Ordering::AcqRel);
        // Keep answering until every core has all its replies.
        let deadline = time::now() + Duration::from_secs(4);
        while STORM_DONE.load(Ordering::Acquire) < n * (round + 1) {
            assert!(time::now() < deadline, "CPU {me}: the other cores never finished");
            sleep(Duration::from_micros(100)).await;
        }
    });
    assert_eq!(heap_allocations(me), allocations_before, "CPU {me}: the request phase allocated");
    assert_eq!(replies.get(), ((n - 1) * per_pair) as u64, "CPU {me}: replies missing");
    assert_eq!(requests_served(me) - served_before, ((n - 1) * per_pair) as u64, "CPU {me}: served a wrong number");
    assert_eq!(requests_in_flight(), 0);
    replies.get()
}

fn storm(per_pair: usize, tasks: usize) {
    let n = cores();
    let mut cores_done = 0;
    let mut total = 0;
    run_on_all(storm_here, storm_arg(per_pair, tasks), |_, replies| {
        cores_done += 1;
        total += replies;
    })
    .expect("run_on_all failed");
    STORM_ROUND.fetch_add(1, Ordering::AcqRel);
    assert_eq!(cores_done, n);
    assert_eq!(total, (n * (n - 1) * per_pair) as u64);
}

#[test_case]
fn many_concurrent_requests_from_every_core_to_every_other_all_get_their_replies() {
    // 8 tasks per peer, so each core has up to 24 requests in flight at once, and every core is a requester and a
    // responder at the same time.
    storm(2000, 8);
}

#[test_case]
fn a_steady_stream_of_requests_allocates_nothing() {
    // One task per peer: the window is long and every core alternates between requesting and answering. `storm_here`
    // checks the allocation count on each core around the whole request phase.
    storm(3000, 1);
}

// ---------------------------------------------------------------------------------------------------------------------
// Sleeping and doorbells

/// Every idle AP sleeps (its sleep flag is up and its halt count rises when a message wakes it); a one-way message to
/// a sleeping AP wakes it through a doorbell IPI and is handled within a bound (logged).
#[test_case]
fn idle_aps_sleep_and_a_message_wakes_one_within_a_bound() {
    let n = cores();
    let mut ipis_before = Vec::new();
    for ap in 1..n {
        ipis_before.push(run_on(ap, wake_ipis_here, 0).expect("call failed"));
    }
    let mut worst = 0;
    let mut total = 0;
    for (ap, note) in NOTES.iter().enumerate().take(n).skip(1) {
        assert!(spin_until(Duration::from_secs(1), || is_sleeping(ap)), "CPU {ap} never went to sleep");
        // Give the `hlt` a moment (the flag goes up just before it).
        time::busy_wait(Duration::from_micros(200));
        let (halts_before, notes_before) = (halts(ap), notes(ap));
        let start = time::now();
        assert!(mesh::send(ap, note_message()).is_ok());
        assert!(spin_until(Duration::from_secs(1), || notes(ap) > notes_before), "CPU {ap} never handled the note");
        let latency = note.at.load(Ordering::Relaxed).saturating_sub(start.as_nanos());
        assert!(latency < ns(Duration::from_millis(100)), "CPU {ap} took {latency} ns to wake");
        assert!(halts(ap) > halts_before, "CPU {ap} handled the note without coming back from hlt");
        worst = worst.max(latency);
        total += latency;
    }
    for ap in 1..n {
        let ipis = run_on(ap, wake_ipis_here, 0).expect("call failed");
        assert!(ipis > ipis_before[ap - 1], "CPU {ap} woke without a doorbell IPI");
    }
    info!("reactor: wake of a sleeping AP by a mesh message: mean {} ns, worst {worst} ns", total / (n as u64 - 1));
}

/// A core that keeps running (a task that always yields) gets no doorbell IPI however many messages arrive.
#[test_case]
fn a_busy_core_gets_no_doorbell_ipis() {
    static STOP: AtomicBool = AtomicBool::new(false);
    static SPINNING: AtomicBool = AtomicBool::new(false);
    const NOTES_SENT: u64 = 2000;
    async fn spinner(_: usize) {
        SPINNING.store(true, Ordering::Release);
        while !STOP.load(Ordering::Acquire) {
            yield_now().await;
        }
        SPINNING.store(false, Ordering::Release);
    }
    fn send_notes(dst: usize) -> u64 {
        let deadline = time::now() + Duration::from_secs(2);
        let mut sent = 0;
        while sent < NOTES_SENT {
            match mesh::send(dst, note_message()) {
                Ok(()) => sent += 1,
                Err(mesh::SendError::Full(_)) => assert!(time::now() < deadline, "CPU {dst} stopped taking notes"),
                Err(e) => panic!("send failed: {e:?}"),
            }
        }
        sent
    }
    if cores() < 3 {
        return;
    }
    STOP.store(false, Ordering::Release);
    assert_eq!(spawn_on(2, spinner, 0), Ok(()));
    assert!(spin_until(Duration::from_secs(1), || SPINNING.load(Ordering::Acquire)), "the spinner never started");
    let ipis_before = run_on(2, wake_ipis_here, 0).expect("call failed");
    let notes_before = notes(2);
    assert_eq!(run_on(1, send_notes, 2), Ok(NOTES_SENT));
    assert!(
        spin_until(Duration::from_secs(1), || notes(2) == notes_before + NOTES_SENT),
        "CPU 2 handled {} of {NOTES_SENT} notes",
        notes(2) - notes_before
    );
    let ipis = run_on(2, wake_ipis_here, 0).expect("call failed") - ipis_before;
    STOP.store(true, Ordering::Release);
    assert!(spin_until(Duration::from_secs(1), || !SPINNING.load(Ordering::Acquire)), "the spinner never stopped");
    assert_eq!(ipis, 0, "a running core got {ipis} doorbell IPIs");
}

// ---------------------------------------------------------------------------------------------------------------------
// Timers

/// On the calling core: `sleep` never completes early (several lengths), timers fire in deadline order with ties in
/// FIFO order, `timeout` fires (and does not when the future is faster), and an idle core is woken by its LAPIC timer.
/// Returns the worst lateness in ns.
fn timers_here(_: usize) -> u64 {
    let me = get_cpu_id();
    // SAFETY: tests run on cores past `per_cpu_init`.
    let timer_irqs = &unsafe { get_cpu_info() }.timer_interrupts;
    let irqs_before = timer_irqs.load(Ordering::Relaxed);
    let worst = block_on(async {
        let mut worst = 0;
        for d in [0, 1_000, 100_000, 1_000_000, 3_000_000] {
            let d = Duration::from_nanos(d);
            let start = time::now();
            sleep(d).await;
            let took = time::now() - start;
            assert!(took >= d, "CPU {me}: sleep({d:?}) completed after {took:?}");
            worst = worst.max(ns(took - d));
        }
        let start = time::now();
        assert_eq!(timeout(Duration::from_millis(2), pending::<()>()).await, Err(Elapsed));
        assert!(time::now() - start >= Duration::from_millis(2), "CPU {me}: timeout fired early");
        assert_eq!(timeout(Duration::from_millis(50), sleep(Duration::from_millis(1))).await, Ok(()));
        worst
    });

    // Order: deadlines base+3, base+1 (a), base+1 (b), base+2 ms, spawned in that order.
    let order: Rc<RefCell<Vec<u32>>> = Rc::default();
    let done = Countdown::new(4);
    let base = time::now() + Duration::from_millis(2);
    for (id, at) in [(3u32, 3u64), (1, 1), (2, 1), (4, 2)] {
        let (order, done) = (order.clone(), done.clone());
        let deadline = base + Duration::from_millis(at);
        let task = async move {
            sleep_until(deadline).await;
            assert!(time::now() >= deadline, "CPU {me}: a timer fired early");
            order.borrow_mut().push(id);
            done.done();
        };
        assert!(spawn(task).is_ok());
    }
    block_on(done.wait());
    assert_eq!(*order.borrow(), [1, 2, 4, 3], "CPU {me}: timers out of deadline/FIFO order");
    assert_eq!(timers_armed(), 0, "CPU {me}: timers left armed");
    assert!(timer_irqs.load(Ordering::Relaxed) > irqs_before, "CPU {me}: no LAPIC timer interrupt woke the loop");
    worst
}

#[test_case]
fn sleep_never_fires_early_timeouts_fire_and_timers_keep_order() {
    let mut cores_done = 0;
    let mut worst = 0;
    run_on_all(timers_here, 0, |_, late| {
        cores_done += 1;
        worst = worst.max(late);
    })
    .expect("run_on_all failed");
    assert_eq!(cores_done, cores());
    info!("reactor: sleep lateness, worst over all cores: {worst} ns");
}

// ---------------------------------------------------------------------------------------------------------------------
// Measurements (logged, not asserted)

/// Sequential request/response round trips from this core to `arg`; logs median and p99.
fn latency_here(dst: usize) -> u64 {
    const ROUNDS: usize = if cfg!(debug_assertions) { 5_000 } else { 20_000 };
    let me = get_cpu_id();
    let mut samples = Vec::with_capacity(ROUNDS);
    block_on(async {
        for i in 0..ROUNDS as u64 {
            let start = time::tsc::read();
            let reply = request(dst, echo_message(i, me as u64)).await.expect("request failed");
            samples.push(time::tsc::read() - start);
            check_echo(&reply, i, me as u64, dst);
        }
    });
    samples.sort_unstable();
    let (median, p99) = (ticks_to_ns(samples[ROUNDS / 2]), ticks_to_ns(samples[ROUNDS * 99 / 100]));
    info!("reactor: request/response CPU {me} -> CPU {dst}, {ROUNDS} round trips: median {median} ns, p99 {p99} ns");
    1
}

/// `TASKS_IN_FLIGHT` tasks on this core, each sending requests to `dst` back to back, for a fixed number of requests;
/// logs requests per second.
fn throughput_here(dst: usize) -> u64 {
    const TASKS_IN_FLIGHT: usize = 32;
    const REQUESTS: usize = if cfg!(debug_assertions) { 50_000 } else { 400_000 };
    let me = get_cpu_id();
    let done = Countdown::new(TASKS_IN_FLIGHT);
    let start = time::now();
    block_on(async {
        for t in 0..TASKS_IN_FLIGHT {
            let done = done.clone();
            let task = async move {
                for i in 0..REQUESTS / TASKS_IN_FLIGHT {
                    request(dst, echo_message(i as u64, t as u64)).await.expect("request failed");
                }
                done.done();
            };
            assert!(spawn(task).is_ok());
        }
        done.wait().await;
    });
    let elapsed = time::now() - start;
    let per_sec = (REQUESTS as u128 * 1_000_000_000 / elapsed.as_nanos().max(1)) as u64;
    info!(
        "reactor: {TASKS_IN_FLIGHT} tasks on CPU {me} -> CPU {dst}: {REQUESTS} requests in {elapsed:?}, {per_sec} req/s"
    );
    1
}

#[test_case]
fn measure_request_latency_and_throughput() {
    let n = cores();
    // Two APs if there are, so neither side is the BSP running this test.
    let (a, b) = if n >= 3 { (1, 2) } else { (0, 1) };
    let run = |f: fn(usize) -> u64| if a == 0 { f(b) } else { run_on(a, f, b).expect("call failed") };
    assert_eq!(run(latency_here), 1);
    assert_eq!(run(throughput_here), 1);
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer): lost wakeups, doorbell economy, the task budget, request edge cases, timer edge cases

/// `STATS.announced` of core `cpu`: sleeps it announced (some ended at the re-check, without `hlt`).
fn announced(cpu: usize) -> u64 {
    super::STATS[cpu].announced.load(Ordering::Relaxed)
}

/// Mesh messages core `cpu`'s loop dispatched.
fn messages(cpu: usize) -> u64 {
    super::STATS[cpu].messages.load(Ordering::Relaxed)
}

/// A wake for one task from another core: [`fire`](Signal::fire) bumps `sent` and wakes the registered waker (on
/// another core: through the task's inbox and its doorbell); the task awaits [`next`](Signal::next). The waker
/// sits in a spin lock (cold test path); `fire` wakes outside it.
struct Signal {
    sent: AtomicU64,
    seen: AtomicU64,
    /// `time::now()` in ns when the task last saw a `fire`.
    at: AtomicU64,
    waker: spin::Mutex<Option<Waker>>,
}

impl Signal {
    const fn new() -> Signal {
        Signal {
            sent: AtomicU64::new(0),
            seen: AtomicU64::new(0),
            at: AtomicU64::new(0),
            waker: spin::Mutex::new(None),
        }
    }

    fn fire(&self) {
        self.sent.fetch_add(1, Ordering::AcqRel);
        let waker = self.waker.lock().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn registered(&self) -> bool {
        self.waker.lock().is_some()
    }

    /// Completes once `fire` was called more often than this task has seen.
    async fn next(&'static self) {
        let seen = self.seen.load(Ordering::Relaxed);
        let sent = poll_fn(|cx| {
            let sent = self.sent.load(Ordering::Acquire);
            if sent > seen {
                return Poll::Ready(sent);
            }
            *self.waker.lock() = Some(cx.waker().clone());
            // Re-check after registering: a `fire` in between found no waker.
            let sent = self.sent.load(Ordering::Acquire);
            if sent > seen { Poll::Ready(sent) } else { Poll::Pending }
        })
        .await;
        self.at.store(time::now().as_nanos(), Ordering::Relaxed);
        self.seen.store(sent, Ordering::Release);
    }
}

const SWEEP_NOTE: usize = 0;
const SWEEP_BATCH: usize = 1;
const SWEEP_WAKE: usize = 2;
/// Hand-offs per sweep: 6000 in release builds (the `--release` ci stage runs the full sweep), 1500 in debug builds
/// (the debug x2APIC and xAPIC stages), which still cross the sleep transition hundreds of times.
const SWEEP_ROUNDS: u64 = if cfg!(debug_assertions) { 1500 } else { 6000 };
const SWEEP_BATCH_LEN: usize = 3;
/// Staircase step of `sweep`'s aim, in ns.
const SWEEP_STEP: u64 = 10;
static SWEEP_SIGNAL: Signal = Signal::new();

/// What core `dst` has handled so far in sweep `mode`, and when it handled the last one (ns of `time::now()`).
fn sweep_progress(dst: usize, mode: usize) -> (u64, u64) {
    if mode == SWEEP_WAKE {
        let seen = SWEEP_SIGNAL.seen.load(Ordering::Acquire);
        (seen, SWEEP_SIGNAL.at.load(Ordering::Relaxed))
    } else {
        let count = notes(dst);
        (count, NOTES[dst].at.load(Ordering::Relaxed))
    }
}

async fn sweep_target(rounds: usize) {
    for _ in 0..rounds {
        SWEEP_SIGNAL.next().await;
    }
}

/// From the calling core: `SWEEP_ROUNDS` rounds of handing one piece of work to core `dst` (`mode`: one `mesh::send`, a
/// `send_batch` of `SWEEP_BATCH_LEN`, or a remote wake of a task there) and waiting until `dst` handled it. Each
/// hand-off comes a delay after `dst` handled the previous one, aimed at the moment `dst`'s loop stops polling and goes
/// to sleep (announce, re-check, arm, `hlt`), where a missing fence, re-check or `cli` would lose the wakeup. The aim
/// is found by a staircase (it adapts to the build and the accelerator): on even rounds the delay is the estimate,
/// which moves `SWEEP_STEP` down if the hand-off found `dst`'s sleep flag up and up if not, so it settles on the
/// instant the flag goes up; odd rounds add an offset sweeping `-1 µs ..= +2 µs` around it in 37 ns steps (the re-check
/// and the `hlt` come just after the flag). A lost wakeup leaves `dst` halted with the work pending (no timer armed,
/// nothing else wakes it): the round's 1 s deadline fails. Returns how many hand-offs found `dst`'s sleep flag up just
/// before.
fn sweep(dst: usize, mode: usize) -> u64 {
    let mut estimate = ns(super::IDLE_POLL);
    let (mut done, mut last_at) = sweep_progress(dst, mode);
    let mut asleep = 0;
    for round in 0..SWEEP_ROUNDS {
        let delay = if round % 2 == 0 { estimate } else { (estimate + (round / 2 * 37) % 3_000).saturating_sub(1_000) };
        let send_at = last_at + delay;
        while time::now().as_nanos() < send_at {
            core::hint::spin_loop();
        }
        let was_asleep = is_sleeping(dst);
        asleep += u64::from(was_asleep);
        if round % 2 == 0 {
            estimate = if was_asleep { estimate.saturating_sub(SWEEP_STEP) } else { estimate + SWEEP_STEP };
        }
        let per_round = match mode {
            SWEEP_NOTE => {
                assert!(mesh::send(dst, note_message()).is_ok(), "send failed");
                1
            }
            SWEEP_BATCH => {
                let batch = [note_message(); SWEEP_BATCH_LEN];
                assert_eq!(mesh::send_batch(dst, &batch), Ok(SWEEP_BATCH_LEN));
                SWEEP_BATCH_LEN as u64
            }
            _ => {
                SWEEP_SIGNAL.fire();
                1
            }
        };
        let deadline = time::now() + Duration::from_secs(1);
        loop {
            let (now_done, at) = sweep_progress(dst, mode);
            if now_done >= done + per_round {
                (done, last_at) = (now_done, at);
                break;
            }
            assert!(
                time::now() < deadline,
                "lost wakeup: CPU {dst} never handled round {round} (mode {mode}), handed over {delay} ns after its \
                 last work; its sleep flag is {}",
                is_sleeping(dst)
            );
            core::hint::spin_loop();
        }
    }
    SWEEP_AIM.store(estimate, Ordering::Relaxed);
    asleep
}

/// `sweep`'s final aim (for the log).
static SWEEP_AIM: AtomicU64 = AtomicU64::new(0);

/// Runs `sweep` from the BSP to CPU 1 and checks the doorbells: some hand-offs found CPU 1 asleep and some awake (the
/// sweep crossed the transition), doorbells were rung, and never more than one per announced sleep.
///
/// Mutation checks (KVM, 4 vCPUs; ~0.65 s per mode): removing the sleep re-check (or only its mesh or executor part),
/// or the doorbell call in `mesh::send`, `send_batch` or `Kernel::wake_remote`, fails within ~50 rounds in every build.
/// Removing the fence in `SleepFlag::needs_doorbell` fails the mesh modes in release builds within ~150 rounds (the
/// inbox's locked RMWs already fence the remote-wake path on x86); replacing `announce`'s swap and fence by a plain
/// store fails in release within ~500 rounds and in debug in about half the runs. Removing only `announce`'s fence is
/// invisible on x86 (the swap is a locked `xchg`) and the `cli` before it only matters if an IPI could arrive within
/// the ~100 ns between the re-check and `hlt`; loom covers both.
fn sweep_to_cpu1(mode: usize) {
    cores();
    let dst = 1;
    if mode == SWEEP_WAKE {
        assert_eq!(spawn_on(dst, sweep_target, SWEEP_ROUNDS as usize), Ok(()));
        assert!(spin_until(Duration::from_secs(1), || SWEEP_SIGNAL.registered()), "the target task never waited");
    }
    let ipis_before = run_on(dst, wake_ipis_here, 0).expect("call failed");
    let announced_before = announced(dst);
    let start = time::now();
    let asleep = sweep(dst, mode);
    let took = time::now() - start;
    let ipis = run_on(dst, wake_ipis_here, 0).expect("call failed") - ipis_before;
    let sleeps = announced(dst) - announced_before;
    info!(
        "reactor: sweep mode {mode}: {SWEEP_ROUNDS} hand-offs in {took:?}, {asleep} found CPU {dst} asleep (aim {} ns \
         after its last work); {ipis} doorbells for {sleeps} announced sleeps",
        SWEEP_AIM.load(Ordering::Relaxed)
    );
    assert!(asleep > 0 && asleep < SWEEP_ROUNDS, "the sweep missed the sleep transition ({asleep} found it asleep)");
    assert!(ipis > 0, "no hand-off needed a doorbell");
    assert!(ipis <= sleeps, "{ipis} doorbells for {sleeps} announced sleeps");
    if mode == SWEEP_WAKE {
        assert!(!SWEEP_SIGNAL.registered(), "the target task did not finish");
    }
}

#[test_case]
fn messages_sent_across_the_receivers_sleep_transition_are_never_lost() {
    sweep_to_cpu1(SWEEP_NOTE);
}

#[test_case]
fn batches_sent_across_the_receivers_sleep_transition_are_never_lost() {
    sweep_to_cpu1(SWEEP_BATCH);
}

#[test_case]
fn remote_task_wakes_across_the_owners_sleep_transition_are_never_lost() {
    sweep_to_cpu1(SWEEP_WAKE);
}

/// A batch to a halted core rings its doorbell once; a burst of single sends to a halted core rings it at most once per
/// sleep it announced (the first sender to see the flag clears it).
#[test_case]
fn a_sleeping_core_gets_one_doorbell_per_batch_and_at_most_one_per_announced_sleep() {
    cores();
    let dst = 1;
    let ipis = || run_on(dst, wake_ipis_here, 0).expect("call failed");
    let settle = || {
        assert!(spin_until(Duration::from_secs(1), || is_sleeping(dst)), "CPU {dst} never went to sleep");
        // In `hlt` by now (the flag goes up just before it).
        time::busy_wait(Duration::from_micros(300));
    };
    let wait_notes = |n: u64| {
        assert!(spin_until(Duration::from_secs(1), || notes(dst) >= n), "CPU {dst} handled {} of {n}", notes(dst));
    };

    let before = ipis();
    settle();
    let notes_before = notes(dst);
    let batch = [note_message(); 64];
    assert_eq!(mesh::send_batch(dst, &batch), Ok(64));
    wait_notes(notes_before + 64);
    assert_eq!(ipis() - before, 1, "a batch to a halted core did not ring exactly one doorbell");

    const BURST: u64 = 200;
    let before = ipis();
    settle();
    let announced_before = announced(dst);
    let notes_before = notes(dst);
    let deadline = time::now() + Duration::from_secs(1);
    let mut sent = 0;
    while sent < BURST {
        match mesh::send(dst, note_message()) {
            Ok(()) => sent += 1,
            Err(mesh::SendError::Full(_)) => assert!(time::now() < deadline, "CPU {dst} stopped taking notes"),
            Err(e) => panic!("send failed: {e:?}"),
        }
    }
    wait_notes(notes_before + BURST);
    let rung = ipis() - before;
    let sleeps = announced(dst) - announced_before;
    info!("reactor: a burst of {BURST} sends to a halted core rang {rung} doorbells ({sleeps} sleeps announced)");
    assert!(rung >= 1, "the burst never rang the halted core");
    // `+ 1`: the sleep the burst found may have been counted just after `settle` saw the flag.
    assert!(rung <= sleeps + 1, "a burst rang {rung} doorbells for {sleeps} announced sleeps");
}

/// A task that wakes itself on every poll keeps the BSP's loop busy, but the per-pass task budget still lets timers
/// expire and the mesh be polled: a 2 ms sleep ends on time and a request gets its reply while it spins.
#[test_case]
fn a_task_that_always_wakes_itself_starves_neither_timers_nor_the_mesh() {
    cores();
    let base = live_tasks();
    let stop = Rc::new(Cell::new(false));
    let polls = Rc::new(Cell::new(0u64));
    let (s, p) = (stop.clone(), polls.clone());
    let spinner = async move {
        // Bounded, so a starved loop still ends (and the assertions below report it).
        let end = time::now() + Duration::from_millis(500);
        while !s.get() && time::now() < end {
            p.set(p.get() + 1);
            yield_now().await;
        }
    };
    assert!(spawn(spinner).is_ok());
    let (slept, reply) = block_on(async {
        let start = time::now();
        sleep(Duration::from_millis(2)).await;
        let slept = time::now() - start;
        (slept, request(1, echo_message(9, 10)).await)
    });
    let spun = polls.get();
    stop.set(true);
    block_on(async {
        while live_tasks() > base {
            yield_now().await;
        }
    });
    assert!(spun > 10, "the spinner did not run alongside ({spun} polls)");
    assert!(slept < Duration::from_millis(100), "a self-waking task delayed a 2 ms sleep to {slept:?}");
    check_echo(&reply.expect("request failed"), 9, 10, 1);
}

/// On this core: `arg` tasks at once pause 50 times each in `next_turn`, more of them than the queue has room for when
/// `arg` is large; the passes (device polls) from the first pause to the last end.
fn pauses_here(arg: usize) -> u64 {
    let left = Countdown::new(arg);
    let start = device_polls(get_cpu_id());
    for _ in 0..arg {
        let left = left.clone();
        let paused = async move {
            for _ in 0..50 {
                let before = device_polls(get_cpu_id());
                next_turn().await;
                assert!(device_polls(get_cpu_id()) > before, "a pause ended in the pass it began in");
            }
            left.done();
        };
        assert!(spawn(paused).is_ok());
    }
    block_on(left.wait());
    device_polls(get_cpu_id()) - start
}

/// A pause ends in a later pass, with the devices polled in between, also when more tasks pause than the queue holds;
/// all of them go on together, so the passes are about as many as one task's pauses.
#[test_case]
fn a_pause_until_the_next_turn_crosses_a_pass() {
    cores();
    assert_eq!(run_on(1, install_idle_device, 0), Ok(0), "install refused");
    for tasks in [1, 16, 17, 60] {
        let passes = run_on(1, pauses_here, tasks).expect("run_on");
        assert!((50..=60).contains(&passes), "{tasks} tasks pausing 50 times took {passes} passes");
    }
    assert_eq!(run_on(1, remove_device, 0), Ok(0), "remove refused");
    // `block_on`'s own future too, though it is polled between the passes.
    let halted = halts(0);
    block_on(async {
        for _ in 0..1000 {
            next_turn().await;
        }
    });
    assert_eq!(halts(0), halted, "the core slept with a pause queued");
}

/// A pause whose task is woken by something else meanwhile goes on waiting for the next pass, and a pause given up
/// leaves nothing that harms the ones after it.
#[test_case]
fn a_pause_ends_only_with_the_next_turn() {
    cores();
    block_on(async {
        let mut early = pin!(next_turn());
        poll_fn(|cx| {
            for _ in 0..40 {
                assert!(early.as_mut().poll(cx).is_pending(), "it ended without a pass");
            }
            let _ = pin!(next_turn()).poll(cx);
            Poll::Ready(())
        })
        .await;
        early.await;
        next_turn().await;
    });
}

// Requests ------------------------------------------------------------------------------------------------------------

static LATE_DONE: AtomicBool = AtomicBool::new(false);
static LATE_REPLY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn in_flight_here(_: usize) -> u64 {
    requests_in_flight() as u64
}

/// CPU 1: learns which pending entry its next request takes (an answered request to CPU 2, whose entry goes back to
/// the head of the LIFO free list), then sends request A to the BSP (not running its loop) and gives up after 20 ms:
/// A's entry stays taken (abandoned) until its answer comes. Returns the answered request's tag.
fn late_reply_phase1(_: usize) -> u64 {
    let probe = block_on(request(2, echo_message(1, 1))).expect("request failed");
    let gave_up = block_on(timeout(Duration::from_millis(20), request(0, echo_message(0xA, 0xA))));
    assert_eq!(gave_up, Err(Elapsed));
    assert_eq!(requests_in_flight(), 1, "A gave up its entry before its answer came");
    probe.tag
}

/// A task on CPU 1: request B to the BSP, sent while A's entry is still abandoned.
async fn late_reply_phase2(_: usize) {
    if let Ok(Ok(reply)) = timeout(Duration::from_secs(3), request(0, echo_message(0xB, 0xB))).await {
        LATE_REPLY[0].store(reply.payload[0], Ordering::Relaxed);
        LATE_REPLY[1].store(reply.tag, Ordering::Relaxed);
    }
    LATE_DONE.store(true, Ordering::Release);
}

/// A reply that arrives after its request gave up is dropped as stale, and the entry it names is not reused before
/// it arrives: a newer request takes another entry and gets its own reply; the late reply then frees A's entry.
#[test_case]
fn a_late_reply_does_not_complete_a_newer_request() {
    if cores() < 3 {
        return;
    }
    LATE_DONE.store(false, Ordering::Release);
    LATE_REPLY.iter().for_each(|r| r.store(0, Ordering::Relaxed));
    let stale_before = stale_replies(1);
    let probe_tag = run_on(1, late_reply_phase1, 0).expect("call failed");
    assert_eq!(spawn_on(1, late_reply_phase2, 0), Ok(()));
    // B is sent (behind A in CPU 1's ring to the BSP) before the BSP runs its loop.
    assert!(spin_until(Duration::from_secs(1), || run_on(1, in_flight_here, 0) == Ok(2)), "B was never sent");
    // The BSP answers A (late: A was abandoned), then B.
    block_on(async {
        let deadline = time::now() + Duration::from_secs(3);
        while !LATE_DONE.load(Ordering::Acquire) && time::now() < deadline {
            sleep(Duration::from_micros(200)).await;
        }
    });
    assert!(LATE_DONE.load(Ordering::Acquire), "B never finished");
    let (payload, tag) = (LATE_REPLY[0].load(Ordering::Relaxed), LATE_REPLY[1].load(Ordering::Relaxed));
    assert_eq!(payload, 0xB, "request B completed with another reply (payload {payload:#x})");
    // A took the probe's entry; B could not, while A's answer was outstanding.
    assert_ne!(tag & 0xFFFF, probe_tag & 0xFFFF, "B reused A's entry before A's answer came");
    assert!(
        spin_until(Duration::from_secs(1), || stale_replies(1) == stale_before + 1),
        "A's late reply was not stale"
    );
    assert!(spin_until(Duration::from_secs(1), || run_on(1, in_flight_here, 0) == Ok(0)), "A's entry was never freed");
}

static FORGED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// CPU 1: sends the BSP `count` replies with the tags in `FORGED` (payload[0] = 0xF0F0).
fn forge_replies(count: usize) -> u64 {
    for tag in FORGED.iter().take(count) {
        let reply = Message {
            kind: kinds::ECHO,
            flags: super::FLAG_REPLY,
            tag: tag.load(Ordering::Relaxed),
            payload: [0xF0F0, 0, 0, 0, 0, 0],
        };
        assert!(mesh::send(0, reply).is_ok(), "send failed");
    }
    count as u64
}

/// Replies whose tag names no waiting request (a wrong generation, an old one, an index outside the table) are dropped
/// as stale and leave the waiting request alone; the right tag completes it (so the forged tags were close calls).
#[test_case]
fn replies_with_unknown_tags_are_dropped_and_do_not_complete_a_waiting_request() {
    cores();
    let result: Rc<Cell<Option<Result<Message, RequestError>>>> = Rc::default();
    let out = result.clone();
    block_on(async {
        let probe = request(1, echo_message(1, 2)).await.expect("request failed");
        let (index, generation) = (probe.tag & 0xFFFF, probe.tag >> 16);
        // The silent request takes the probe's entry, one generation later; CPU 1 never answers it.
        assert!(spawn(async move { out.set(Some(request(1, Message::new(kinds::TEST_SILENT, 0)).await)) }).is_ok());
        while requests_in_flight() == 0 {
            yield_now().await;
        }
        let waiting = (generation + 1) << 16 | index;
        let forged =
            [(generation + 3) << 16 | index, generation << 16 | index, super::PENDING as u64, waiting | 0xFFFF];
        for (slot, tag) in FORGED.iter().zip(forged) {
            slot.store(tag, Ordering::Relaxed);
        }
        let stale_before = stale_replies(0);
        assert_eq!(run_on(1, forge_replies, forged.len()), Ok(forged.len() as u64));
        let deadline = time::now() + Duration::from_secs(1);
        while stale_replies(0) < stale_before + forged.len() as u64 && time::now() < deadline {
            sleep(Duration::from_micros(100)).await;
        }
        assert_eq!(stale_replies(0), stale_before + forged.len() as u64, "forged replies were not dropped as stale");
        assert!(result.take().is_none(), "a reply with a wrong tag completed the waiting request");
        assert_eq!(requests_in_flight(), 1);

        // The right tag completes it.
        FORGED[0].store(waiting, Ordering::Relaxed);
        assert_eq!(run_on(1, forge_replies, 1), Ok(1));
        let deadline = time::now() + Duration::from_secs(1);
        while requests_in_flight() != 0 && time::now() < deadline {
            sleep(Duration::from_micros(100)).await;
        }
        assert_eq!(stale_replies(0), stale_before + forged.len() as u64);
    });
    let reply = result.take().expect("the right tag did not complete the request").expect("request failed");
    assert_eq!(reply.payload[0], 0xF0F0);
    assert_eq!(requests_in_flight(), 0);
}

/// On the calling core (an AP): `PENDING` requests in flight fill the table, the next one fails with `Busy` at once
/// (it neither waits nor allocates an entry), and once they time out a new request works again.
fn fill_pending_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let done = Countdown::new(super::PENDING);
    let busy = block_on(async {
        for _ in 0..super::PENDING {
            let done = done.clone();
            let task = async move {
                let r = timeout(Duration::from_millis(30), request(2, Message::new(kinds::TEST_SILENT, 0))).await;
                assert_eq!(r, Err(Elapsed), "a silent request got an answer");
                done.done();
            };
            assert!(spawn(task).is_ok(), "CPU {me}: spawn failed");
        }
        let deadline = time::now() + Duration::from_secs(1);
        while requests_in_flight() < super::PENDING {
            assert!(time::now() < deadline, "CPU {me}: only {} requests in flight", requests_in_flight());
            yield_now().await;
        }
        let busy = request(2, echo_message(3, 3)).await;
        assert_eq!(requests_in_flight(), super::PENDING);
        done.wait().await;
        assert_eq!(requests_in_flight(), 0, "CPU {me}: timed-out requests kept their entries");
        let reply = request(2, echo_message(4, 4)).await.expect("a request after the table drained failed");
        check_echo(&reply, 4, 4, 2);
        busy
    });
    assert_eq!(busy, Err(RequestError::Busy), "CPU {me}: a request beyond PENDING did not fail with Busy");
    1
}

#[test_case]
fn a_full_pending_table_fails_the_next_request_with_busy() {
    if cores() < 3 {
        return;
    }
    assert_eq!(run_on(1, fill_pending_here, 0), Ok(1));
}

/// From an AP too, a request to itself or to a missing core fails at once; a one-way message of a kind with no
/// handler is dropped without a reply, while the same kind as a request gets a `NoHandler` reply.
#[test_case]
fn an_ap_cannot_request_itself_and_one_way_messages_get_no_reply() {
    fn bad_destinations(_: usize) -> u64 {
        let (me, n) = (get_cpu_id(), cpu_count());
        for dst in [me, n, MAX_CPUS, usize::MAX] {
            assert_eq!(block_on(request(dst, echo_message(1, 1))), Err(RequestError::NoSuchCore), "CPU {me} -> {dst}");
        }
        assert_eq!(requests_in_flight(), 0);
        1
    }
    cores();
    assert_eq!(run_on(1, bad_destinations, 0), Ok(1));

    const NO_HANDLER_KIND: u32 = 7;
    let (messages_before, stale_before) = (messages(1), stale_replies(0));
    // One-way (no FLAG_REQUEST), with a tag no BSP request has: a reply to it would be counted stale here.
    assert!(mesh::send(1, Message::new(NO_HANDLER_KIND, 0x1234)).is_ok());
    // The same kind as a request: its NoHandler reply comes back and is counted stale here (no request waits for it).
    let raw_request = Message { flags: super::FLAG_REQUEST, ..Message::new(NO_HANDLER_KIND, u64::MAX) };
    assert!(mesh::send(1, raw_request).is_ok());
    assert!(spin_until(Duration::from_secs(1), || messages(1) >= messages_before + 2), "CPU 1 never took them");
    // A request behind them: its reply comes after any answer to them on the same ring (FIFO), so once it is here every
    // answer they got has been counted (no fixed wait).
    check_echo(&block_on(request(1, echo_message(3, 4))).expect("request failed"), 3, 4, 1);
    assert_eq!(stale_replies(0), stale_before + 1, "a one-way message got a reply (or the request got none)");
}

/// A reply that finds the requester's ring full is kept by the responder and sent once there is room, even though the
/// responder went to sleep meanwhile (the requester draining its ring rings no doorbell: the responder's retry timer
/// must wake it).
#[test_case]
fn a_reply_that_finds_the_ring_full_is_sent_later_even_if_the_responder_sleeps() {
    fn fill_ring_to_the_bsp(_: usize) -> u64 {
        let mut sent = 0;
        while mesh::send(0, note_message()).is_ok() {
            sent += 1;
        }
        sent
    }
    cores();
    let notes_before = notes(0);
    assert_eq!(run_on(1, fill_ring_to_the_bsp, 0), Ok(mesh::RING_CAPACITY as u64), "the ring was not empty");
    let served_before = requests_served(1);
    let mut req = core::pin::pin!(request(1, echo_message(77, 78)));
    // Sends it now (the BSP is not running its loop, so its ring from CPU 1 stays full).
    assert!(req.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert!(spin_until(Duration::from_secs(1), || requests_served(1) > served_before), "CPU 1 never served it");
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(1)), "CPU 1 never went to sleep");
    time::busy_wait(Duration::from_millis(1));
    let reply = block_on(timeout(Duration::from_secs(1), req)).expect("the deferred reply never came");
    check_echo(&reply.expect("request failed"), 77, 78, 1);
    assert_eq!(notes(0), notes_before + mesh::RING_CAPACITY as u64);
    assert_eq!(requests_in_flight(), 0);
}

// Timers --------------------------------------------------------------------------------------------------------------

/// A `Sleep` or `Timeout` dropped before its deadline disarms its timer: the heap does not keep it, and its task is not
/// woken when the deadline passes.
#[test_case]
fn a_dropped_sleep_or_timeout_disarms_its_timer_and_never_wakes_its_task() {
    let base = live_tasks();
    assert_eq!(timers_armed(), 0);
    let polls = Rc::new(Cell::new(0u32));
    let armed_inside = Rc::new(Cell::new(0usize));
    let finish = Rc::new(Cell::new(false));
    let waker: Rc<RefCell<Option<Waker>>> = Rc::default();
    let (p, a, f, w) = (polls.clone(), armed_inside.clone(), finish.clone(), waker.clone());
    let task = poll_fn(move |cx| {
        p.set(p.get() + 1);
        if p.get() == 1 {
            let mut s = core::pin::pin!(sleep(Duration::from_millis(1)));
            assert!(s.as_mut().poll(cx).is_pending());
            let mut t = core::pin::pin!(timeout(Duration::from_millis(1), pending::<()>()));
            assert!(t.as_mut().poll(cx).is_pending());
            a.set(timers_armed());
        }
        *w.borrow_mut() = Some(cx.waker().clone());
        if f.get() { Poll::Ready(()) } else { Poll::Pending }
    });
    assert!(spawn(task).is_ok());
    // The root's own 10 ms sleep is armed too while the task runs.
    block_on(sleep(Duration::from_millis(10)));
    assert_eq!(armed_inside.get(), 3, "the sleep and the timeout did not arm a timer each");
    assert_eq!(timers_armed(), 0, "a dropped sleep or timeout left its timer armed");
    assert_eq!(polls.get(), 1, "a dropped timer woke its task");
    finish.set(true);
    waker.borrow().as_ref().expect("polled").wake_by_ref();
    block_on(yield_now());
    assert_eq!(polls.get(), 2);
    assert_eq!(live_tasks(), base);
}

static REARM: Signal = Signal::new();
static REARM_LONG_DONE: AtomicBool = AtomicBool::new(false);
static REARM_LONG_DEADLINE: AtomicU64 = AtomicU64::new(0);
static REARM_SHORT_TOOK: AtomicU64 = AtomicU64::new(u64::MAX);

/// The long sleep.
const REARM_LONG: Duration = Duration::from_millis(50);

async fn rearm_long(_: usize) {
    let s = sleep(REARM_LONG);
    REARM_LONG_DEADLINE.store(s.deadline().as_nanos(), Ordering::Release);
    s.await;
    REARM_LONG_DONE.store(true, Ordering::Release);
}

async fn rearm_short(_: usize) {
    REARM.next().await;
    let start = time::now();
    sleep(Duration::from_millis(2)).await;
    REARM_SHORT_TOOK.store(ns(time::now() - start), Ordering::Release);
}

/// A core asleep with its LAPIC one-shot armed for a late deadline is woken (a remote task wake), its task adds an
/// earlier deadline, and the next sleep re-arms the one-shot for it: the 2 ms sleep does not wait for the 50 ms one
/// (it ends well before the time left to the long deadline when it started).
#[test_case]
fn an_earlier_deadline_added_after_a_wake_rearms_the_lapic_one_shot() {
    cores();
    REARM_LONG_DONE.store(false, Ordering::Release);
    REARM_LONG_DEADLINE.store(0, Ordering::Release);
    REARM_SHORT_TOOK.store(u64::MAX, Ordering::Release);
    assert_eq!(spawn_on(1, rearm_long, 0), Ok(()));
    assert_eq!(spawn_on(1, rearm_short, 0), Ok(()));
    assert!(spin_until(Duration::from_secs(1), || REARM.registered()), "the short task never waited");
    // Asleep in `hlt`, the one-shot armed for the long deadline.
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(1)), "CPU 1 never went to sleep");
    time::busy_wait(Duration::from_micros(500));
    let halts_before = halts(1);
    let fired_at = time::now().as_nanos();
    REARM.fire();
    let finished = spin_until(Duration::from_secs(1), || REARM_SHORT_TOOK.load(Ordering::Acquire) != u64::MAX);
    assert!(halts(1) > halts_before, "CPU 1 was not asleep when woken: the test proves nothing");
    assert!(finished, "the 2 ms sleep never ended");
    let took = REARM_SHORT_TOOK.load(Ordering::Acquire);
    let left = REARM_LONG_DEADLINE.load(Ordering::Acquire).saturating_sub(fired_at);
    info!("reactor: a 2 ms sleep added under an armed 50 ms one took {took} ns ({left} ns were left of the 50 ms one)");
    assert!(took >= ns(Duration::from_millis(2)), "the 2 ms sleep ended early ({took} ns)");
    assert!(
        left >= ns(Duration::from_millis(20)),
        "only {left} ns were left of the long sleep: the test proves nothing"
    );
    assert!(took < left / 2, "a 2 ms sleep added after a wake waited for the earlier-armed long deadline ({took} ns)");
    assert!(spin_until(Duration::from_secs(1), || REARM_LONG_DONE.load(Ordering::Acquire)), "the long sleep hung");
}

// The allocation counter ----------------------------------------------------------------------------------------------

/// The per-core allocation counter that the no-allocation checks rely on sees one `Box` on the core that made it.
#[test_case]
fn the_allocation_counter_counts_this_cores_allocations() {
    fn one_box(_: usize) -> u64 {
        let me = get_cpu_id();
        let before = heap_allocations(me);
        let b = core::hint::black_box(alloc::boxed::Box::new(me));
        let after = heap_allocations(me);
        drop(b);
        after - before
    }
    assert_eq!(one_box(0), 1);
    assert_eq!(run_on(1, one_box, 0), Ok(1));
}

// Stalled peers, foreign replies, unknown kinds, the LAPIC cache ------------------------------------------------------

/// CPU 1: fills its ring to the BSP with notes; returns how many it sent.
fn fill_ring_to_the_bsp(_: usize) -> u64 {
    let mut sent = 0;
    while mesh::send(0, note_message()).is_ok() {
        sent += 1;
    }
    sent
}

/// CPU 2: one echo request to CPU 1, with a 1 s timeout; returns 1 if the right reply came.
fn echo_from_cpu1(round: usize) -> u64 {
    let reply = block_on(timeout(Duration::from_secs(1), request(1, echo_message(round as u64, 5))));
    match reply {
        Ok(Ok(reply)) => {
            check_echo(&reply, round as u64, 5, 1);
            1
        }
        _ => 0,
    }
}

/// A peer that stops reading (the BSP outside `block_on`, its ring from CPU 1 full) stalls only its own traffic: CPU 1
/// keeps answering CPU 2's requests while a full queue's worth of the BSP's requests waits, and it sleeps (with its
/// retry timer) instead of spinning on the requests it will not read. Once the BSP reads again, every reply arrives.
#[test_case]
fn a_peer_that_stops_reading_stalls_only_its_own_traffic() {
    if cores() < 3 {
        return;
    }
    let notes_before = notes(0);
    assert_eq!(run_on(1, fill_ring_to_the_bsp, 0), Ok(mesh::RING_CAPACITY as u64), "the ring was not empty");
    // Requests whose replies cannot go back: as many as the deferred queue holds, and more (raw tags no BSP request
    // waits for, so every reply is counted stale here).
    const STUCK: u64 = super::DEFERRED as u64 + 8;
    let stale_before = stale_replies(0);
    for i in 0..STUCK {
        let request = Message { flags: super::FLAG_REQUEST, ..echo_message(i, i) };
        assert!(mesh::send(1, request).is_ok(), "send failed");
    }
    // CPU 2's requests still get through, round after round.
    for round in 0..20 {
        assert_eq!(run_on(2, echo_from_cpu1, round), Ok(1), "CPU 1 stopped answering CPU 2 (round {round})");
    }
    // Idle apart from the stalled peer: CPU 1 halts (retry timer) again and again, it does not spin (a spinning loop
    // never halts: the re-check would always find the stalled ring).
    let halts_before = halts(1);
    let start = time::now();
    let halted = spin_until(Duration::from_secs(1), || halts(1) >= halts_before + 5);
    info!("reactor: a core with a stalled peer halted 5 times in {:?}", time::now() - start);
    assert!(halted, "CPU 1 spun on a stalled peer's ring ({} halts in 1 s)", halts(1) - halts_before);
    // The BSP reads again: its notes, then every reply (stale here).
    block_on(async {
        let deadline = time::now() + Duration::from_secs(2);
        while stale_replies(0) < stale_before + STUCK && time::now() < deadline {
            sleep(Duration::from_micros(200)).await;
        }
    });
    assert_eq!(notes(0), notes_before + mesh::RING_CAPACITY as u64);
    assert_eq!(stale_replies(0), stale_before + STUCK, "replies to the stalled peer were lost");
}

/// A reply with the right tag from another core than the request's destination is dropped as stale; the destination's
/// reply then completes the request.
#[test_case]
fn a_reply_from_another_core_than_the_destination_is_stale() {
    if cores() < 3 {
        return;
    }
    let result: Rc<Cell<Option<Result<Message, RequestError>>>> = Rc::default();
    let out = result.clone();
    block_on(async {
        let probe = request(1, echo_message(1, 2)).await.expect("request failed");
        // The silent request takes the probe's entry, one generation later; CPU 1 never answers it.
        assert!(spawn(async move { out.set(Some(request(1, Message::new(kinds::TEST_SILENT, 0)).await)) }).is_ok());
        while requests_in_flight() == 0 {
            yield_now().await;
        }
        let waiting = ((probe.tag >> 16) + 1) << 16 | (probe.tag & 0xFFFF);
        FORGED[0].store(waiting, Ordering::Relaxed);
        let stale_before = stale_replies(0);
        assert_eq!(run_on(2, forge_replies, 1), Ok(1));
        let deadline = time::now() + Duration::from_secs(1);
        while stale_replies(0) == stale_before && time::now() < deadline {
            sleep(Duration::from_micros(100)).await;
        }
        assert_eq!(stale_replies(0), stale_before + 1, "CPU 2's reply was not dropped as stale");
        assert!(result.take().is_none(), "a reply from CPU 2 completed a request to CPU 1");
        assert_eq!(run_on(1, forge_replies, 1), Ok(1));
        while requests_in_flight() != 0 {
            sleep(Duration::from_micros(100)).await;
        }
    });
    let reply = result.take().expect("CPU 1's reply did not complete the request").expect("request failed");
    assert_eq!(reply.payload[0], 0xF0F0);
}

/// A one-way message of a kind with no handler is dropped and counted.
#[test_case]
fn a_one_way_message_of_an_unknown_kind_is_counted() {
    cores();
    let before = super::unknown_kinds(1);
    let messages_before = messages(1);
    assert!(mesh::send(1, Message::new(kinds::COUNT as u32 + 3, 0)).is_ok());
    assert!(mesh::send(1, Message::new(kinds::COUNT as u32 - 1, 0)).is_ok());
    assert!(mesh::send(1, note_message()).is_ok());
    assert!(spin_until(Duration::from_secs(1), || messages(1) >= messages_before + 3), "CPU 1 never took them");
    assert_eq!(super::unknown_kinds(1), before + 2);
}

static LAPIC_SLEEP_DONE: AtomicBool = AtomicBool::new(false);

async fn lapic_sleeper(ms: usize) {
    sleep(Duration::from_millis(ms as u64)).await;
    LAPIC_SLEEP_DONE.store(true, Ordering::Release);
}

/// On the calling core, outside the reactor's arming: disarms the LAPIC one-shot.
fn disarm_here(_: usize) -> u64 {
    // SAFETY: an AP past `per_cpu_init`; the closure does not re-enter `with_local_apic`.
    unsafe { with_local_apic(|lapic| lapic.disarm()) };
    1
}

/// On the calling core: arms the LAPIC one-shot 10 s out (replacing the reactor's arming).
fn arm_far_here(_: usize) -> u64 {
    // SAFETY: as in `disarm_here`; `TIMER_VECTOR`'s handler EOIs.
    unsafe { with_local_apic(|lapic| lapic.arm_oneshot(TIMER_VECTOR, Duration::from_secs(10))) };
    1
}

/// Something else programming a sleeping core's LAPIC timer between two passes of its loop (a `run_on` body here)
/// does not lose the wakeup of a task sleeping on it: the next sleep sees the timer's epoch changed and re-arms.
#[test_case]
fn another_lapic_arming_between_passes_does_not_lose_a_sleeping_tasks_wakeup() {
    cores();
    for (name, meddle) in [("disarm", disarm_here as fn(usize) -> u64), ("arm 10 s", arm_far_here)] {
        LAPIC_SLEEP_DONE.store(false, Ordering::Release);
        assert_eq!(spawn_on(1, lapic_sleeper, 30), Ok(()));
        // Asleep with its one-shot armed for the 30 ms deadline.
        assert!(spin_until(Duration::from_secs(1), || is_sleeping(1)), "CPU 1 never went to sleep");
        time::busy_wait(Duration::from_micros(300));
        assert_eq!(run_on(1, meddle, 0), Ok(1));
        assert!(
            spin_until(Duration::from_secs(1), || LAPIC_SLEEP_DONE.load(Ordering::Acquire)),
            "a 30 ms sleep never ended after a {name} of the LAPIC timer between passes"
        );
    }
}

static FAR_STOP: Signal = Signal::new();
static FAR_DONE: AtomicBool = AtomicBool::new(false);

/// Sleeps until `deadline` (ns of `time::now()`), or until `FAR_STOP` fires.
async fn far_sleeper(deadline: usize) {
    let mut far = sleep_until(time::Instant::from_nanos(deadline as u64));
    let mut stop = pin!(FAR_STOP.next());
    poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        assert!(Pin::new(&mut far).poll(cx).is_pending(), "a sleep centuries long ended");
        Poll::Pending
    })
    .await;
    FAR_DONE.store(true, Ordering::Release);
}

/// On the calling core: `arm_oneshot` in count mode (`arg` 0) or in the mode the CPU offers (1).
fn timer_mode_here(native: usize) -> u64 {
    // SAFETY: an AP past `per_cpu_init`; the closure does not re-enter `with_local_apic`.
    unsafe {
        with_local_apic(|lapic| {
            let has = raw_cpuid::CpuId::new().get_feature_info().is_some_and(|f| f.has_tsc_deadline());
            lapic.set_uses_tsc_deadline(native != 0 && has);
            u64::from(lapic.uses_tsc_deadline())
        })
    }
}

/// A core whose only timer is centuries away (a deadline taken from stored data: a key's expiry) halts and stays
/// halted: the one-shot is armed for the longest delay the LAPIC takes, not for a deadline that wrapped into the
/// past and fires at every sleep. In the timer mode the CPU offers and in count mode.
#[test_case]
fn a_core_whose_only_timer_is_centuries_away_stays_asleep() {
    cores();
    let centuries = Duration::from_secs(300 * 365 * 86_400);
    for native in [1, 0] {
        let deadline_mode = run_on(1, timer_mode_here, native).expect("run_on") == 1;
        if native == 1 && !deadline_mode {
            // Count mode is the other iteration.
            crate::s_print!("(TSC-deadline mode skipped) ");
            continue;
        }
        for deadline in [u64::MAX, u64::MAX - 1, ns(centuries), time::now().as_nanos() + ns(centuries)] {
            FAR_DONE.store(false, Ordering::Release);
            assert_eq!(spawn_on(1, far_sleeper, deadline as usize), Ok(()));
            assert!(spin_until(Duration::from_secs(1), || FAR_STOP.registered()), "the sleeper never ran");
            assert!(spin_until(Duration::from_secs(1), || is_sleeping(1)), "CPU 1 never went to sleep");
            time::busy_wait(Duration::from_micros(500));
            let before = halts(1);
            time::busy_wait(Duration::from_millis(40));
            let woke = halts(1) - before;
            // A snapshot may fall between two halts (an interrupt of something else): asleep again within a bound.
            let asleep = spin_until(Duration::from_secs(1), || is_sleeping(1));
            FAR_STOP.fire();
            assert!(spin_until(Duration::from_secs(1), || FAR_DONE.load(Ordering::Acquire)), "the sleeper hung");
            // An interrupt of something else may end a halt or two; a timer in the past ends thousands.
            assert!(
                woke <= 3,
                "CPU 1 came back from hlt {woke} times in 40 ms with a timer at {deadline} ns (TSC-deadline mode: \
                 {deadline_mode})"
            );
            assert!(asleep, "CPU 1 did not go back to sleep with a timer at {deadline} ns ({deadline_mode})");
        }
    }
    run_on(1, timer_mode_here, 1).expect("run_on");
}

static CLAMPED_TOOK: AtomicU64 = AtomicU64::new(0);

async fn clamped_sleeper(ms: usize) {
    let start = time::now();
    sleep(Duration::from_millis(ms as u64)).await;
    CLAMPED_TOOK.store(ns(time::now() - start), Ordering::Release);
}

/// On the calling core: the longest delay the LAPIC one-shot is armed for becomes `us` microseconds (0: the usual
/// one again). Returns this core's timer interrupts so far.
fn clamp_oneshot_here(us: usize) -> u64 {
    let max = if us == 0 { crate::cpu::lapic::MAX_ONESHOT } else { Duration::from_micros(us as u64) };
    // SAFETY: an AP past `per_cpu_init`; the closure does not re-enter `with_local_apic`.
    unsafe { with_local_apic(|lapic| lapic.set_max_oneshot(max)) };
    super::timer_interrupts()
}

/// A sleep longer than the longest delay the LAPIC one-shot is armed for ends on time: the timer fires early, the
/// core finds nothing due, and its next sleep arms again (the clamp made 2 ms here, so a 40 ms sleep sees many early
/// fires; in production the clamp is ten minutes). Never early, and not late by the clamp.
#[test_case]
fn a_sleep_longer_than_the_longest_one_shot_ends_on_time_after_early_fires() {
    cores();
    const SLEEP_MS: u64 = 40;
    for native in [1, 0] {
        let deadline_mode = run_on(1, timer_mode_here, native).expect("run_on") == 1;
        if native == 1 && !deadline_mode {
            // Count mode is the other iteration.
            crate::s_print!("(TSC-deadline mode skipped) ");
            continue;
        }
        let fired_before = run_on(1, clamp_oneshot_here, 2_000).expect("run_on");
        let halts_before = halts(1);
        CLAMPED_TOOK.store(0, Ordering::Release);
        assert_eq!(spawn_on(1, clamped_sleeper, SLEEP_MS as usize), Ok(()));
        let done = spin_until(Duration::from_secs(5), || CLAMPED_TOOK.load(Ordering::Acquire) != 0);
        let fired = run_on(1, clamp_oneshot_here, 0).expect("run_on") - fired_before;
        let halted = halts(1) - halts_before;
        assert!(done, "a {SLEEP_MS} ms sleep under a 2 ms clamp never ended (TSC-deadline mode: {deadline_mode})");
        let took = CLAMPED_TOOK.load(Ordering::Acquire);
        info!(
            "reactor: a {SLEEP_MS} ms sleep under a 2 ms one-shot clamp took {took} ns, {fired} timer interrupts, \
             {halted} halts (TSC-deadline mode: {deadline_mode})"
        );
        assert!(took >= ns(Duration::from_millis(SLEEP_MS)), "the sleep ended early ({took} ns)");
        assert!(took < ns(Duration::from_millis(SLEEP_MS + 500)), "the sleep ended late ({took} ns)");
        // 20 clamps fit; a few are enough to show that the timer fired early and was armed again each time.
        assert!(fired >= 5 && halted >= 5, "{fired} timer interrupts and {halted} halts: the clamp was not in use");
    }
    run_on(1, timer_mode_here, 1).expect("run_on");
}

// Reply room: no deadlock between two cores --------------------------------------------------------------------------

static PAIR_START: AtomicUsize = AtomicUsize::new(0);
static PAIR_SENT: AtomicUsize = AtomicUsize::new(0);
static PAIR_FLOODED: AtomicUsize = AtomicUsize::new(0);
static PAIR_NOTES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static PAIR_DONE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static PAIR_MORE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static PAIR_FLOOD_DONE: AtomicUsize = AtomicUsize::new(0);

/// The other one of CPUs 1 and 2.
fn pair_other() -> usize {
    3 - get_cpu_id()
}

/// Spins (keeping this core's loop from reading its rings) until `counter` reaches 2 or 1 s passed.
fn pair_barrier(counter: &AtomicUsize) {
    counter.fetch_add(1, Ordering::AcqRel);
    let deadline = time::now() + Duration::from_secs(1);
    while counter.load(Ordering::Acquire) < 2 && time::now() < deadline {
        core::hint::spin_loop();
    }
}

/// The task on CPU 1 and CPU 2: queues the flood task behind itself, waits for the other core (both stop reading
/// their rings from here until both have flooded: all of it runs in one pass), sends one request to the other core
/// (the first poll of the `await`), then the flood task runs in the same pass. Records 1 (its reply came within 1 s)
/// or 2 (failed).
async fn pair_request(_: usize) {
    use core::pin::pin;
    let (me, other) = (get_cpu_id(), pair_other());
    assert!(spawn(pair_flood()).is_ok(), "spawn failed");
    pair_barrier(&PAIR_START);
    // Two requests, both sent in the first poll: with only one at the head of each ring, the first core to read gives
    // the other one slot of room back, which hides the deadlock this test is about.
    let good = |r: Result<Message, RequestError>, n: u64| {
        let from_other = |m: &Message| m.payload[..2] == [me as u64, n] && m.payload[5] == other as u64;
        r.is_ok_and(|m| from_other(&m))
    };
    let both = async {
        let mut first = pin!(request(other, echo_message(me as u64, 1)));
        let mut second = pin!(request(other, echo_message(me as u64, 2)));
        let (mut a, mut b) = (None, None);
        poll_fn(|cx| {
            if a.is_none()
                && let Poll::Ready(r) = first.as_mut().poll(cx)
            {
                a = Some(good(r, 1));
            }
            if b.is_none()
                && let Poll::Ready(r) = second.as_mut().poll(cx)
            {
                b = Some(good(r, 2));
            }
            match (a, b) {
                (Some(a), Some(b)) => Poll::Ready(a && b),
                _ => Poll::Pending,
            }
        })
        .await
    };
    let ok = timeout(Duration::from_secs(1), both).await == Ok(true);
    PAIR_DONE[me].store(if ok { 1 } else { 2 }, Ordering::Release);
}

/// Flood task (same pass as the request): once both requests are sent, floods one-way notes to the other core until
/// refused, then waits (still not reading) until the other core has flooded too, so both rings hold a request at
/// their head and are then as full as `notify` lets them get.
async fn pair_flood() {
    let (me, other) = (get_cpu_id(), pair_other());
    pair_barrier(&PAIR_SENT);
    let mut sent = 0;
    while super::notify(other, note_message()).is_ok() {
        sent += 1;
    }
    PAIR_NOTES[me].store(sent, Ordering::Release);
    pair_barrier(&PAIR_FLOODED);
    // Then keeps the ring topped up (every slot the other core frees is taken by a note again) until this core's
    // requests are done, at most 1.5 s.
    let end = time::now() + Duration::from_millis(1500);
    let mut more = 0;
    while PAIR_DONE[me].load(Ordering::Acquire) == 0 && time::now() < end {
        while super::notify(other, note_message()).is_ok() {
            more += 1;
        }
        yield_now().await;
    }
    PAIR_MORE[me].store(more, Ordering::Release);
    PAIR_FLOOD_DONE.fetch_add(1, Ordering::AcqRel);
}

/// Two cores that both keep their rings to each other filled with one-way messages (as far as `notify` allows) while
/// each has two requests to the other in flight: all requests still get their replies. Without the reply room
/// (`notify` sending until the ring is full) each core reads the other's request, finds no room for the reply, defers
/// it and stops reading that peer, and every slot the peer frees is taken by a note again: both wait for the other
/// until the floods stop (checked: the requests time out).
#[test_case]
fn two_cores_flooding_each_other_still_answer_each_others_requests() {
    if cores() < 3 {
        return;
    }
    PAIR_START.store(0, Ordering::Release);
    PAIR_SENT.store(0, Ordering::Release);
    PAIR_FLOODED.store(0, Ordering::Release);
    PAIR_FLOOD_DONE.store(0, Ordering::Release);
    PAIR_DONE.iter().chain(&PAIR_NOTES).chain(&PAIR_MORE).for_each(|d| d.store(0, Ordering::Release));
    let notes_before = [notes(1), notes(2)];
    for cpu in [1, 2] {
        assert_eq!(spawn_on(cpu, pair_request, 0), Ok(()));
    }
    let done = spin_until(Duration::from_secs(3), || PAIR_DONE[1..].iter().all(|d| d.load(Ordering::Acquire) != 0));
    let sent = [PAIR_NOTES[1].load(Ordering::Acquire), PAIR_NOTES[2].load(Ordering::Acquire)];
    info!("reactor: two cores flooding each other: {sent:?} notes until refused");
    assert!(done, "a request between two flooding cores never finished (deadlock)");
    for cpu in [1, 2] {
        assert_eq!(PAIR_DONE[cpu].load(Ordering::Acquire), 1, "CPU {cpu}'s request failed or timed out");
    }
    // Each ring held the two requests and the notes: the non-answer half of the ring (`request` module docs).
    let half = (mesh::RING_CAPACITY / 2) as u64;
    assert_eq!(sent, [half - 2; 2], "notes until refused, besides the requests: not the rest of half a ring");
    // Every note arrives.
    assert!(spin_until(Duration::from_secs(2), || PAIR_FLOOD_DONE.load(Ordering::Acquire) == 2), "a flood never ended");
    let total = |cpu: usize| PAIR_NOTES[cpu].load(Ordering::Acquire) + PAIR_MORE[cpu].load(Ordering::Acquire);
    assert!(spin_until(Duration::from_secs(1), || notes(1) == notes_before[0] + total(2)), "CPU 1 lost notes");
    assert!(spin_until(Duration::from_secs(1), || notes(2) == notes_before[1] + total(1)), "CPU 2 lost notes");
}

// Doorbells owed by a pass
// ---------------------------------------------------------------------------------------------

static OWED_NOTES_BEFORE: AtomicU64 = AtomicU64::new(0);
static OWED_SEEN: AtomicU64 = AtomicU64::new(0);

/// On CPU 3 (a `run_on` body): spins up to 100 ms until CPU 1 handled a note after `OWED_NOTES_BEFORE`; returns 1 if it
/// did.
fn wait_for_cpu1_note(_: usize) -> u64 {
    let before = OWED_NOTES_BEFORE.load(Ordering::Acquire);
    u64::from(spin_until(Duration::from_millis(100), || notes(1) > before))
}

/// A task on CPU 2: sends CPU 1 a note (inside a pass: the doorbell is only owed), then waits in `run_on(3, ..)` for
/// CPU 1 to handle it. The wait must ring the owed doorbell first.
async fn note_then_wait(_: usize) {
    assert!(mesh::send(1, note_message()).is_ok());
    let seen = run_on(3, wait_for_cpu1_note, 0).unwrap_or(0);
    OWED_SEEN.store(seen + 1, Ordering::Release);
}

/// A task that sends a note to a sleeping core and then waits in `run_on` rings that core's doorbell before the wait:
/// the note is handled while the task still waits (not only after its pass ends).
#[test_case]
fn a_run_on_wait_inside_a_pass_rings_the_doorbells_the_pass_owes() {
    if cores() < 4 {
        return;
    }
    OWED_SEEN.store(0, Ordering::Release);
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(1)), "CPU 1 never went to sleep");
    time::busy_wait(Duration::from_micros(300));
    OWED_NOTES_BEFORE.store(notes(1), Ordering::Release);
    assert_eq!(spawn_on(2, note_then_wait, 0), Ok(()));
    assert!(spin_until(Duration::from_secs(1), || OWED_SEEN.load(Ordering::Acquire) != 0), "the task never finished");
    assert_eq!(OWED_SEEN.load(Ordering::Acquire), 2, "CPU 1 slept through a note sent before a run_on wait");
}

static BUSY_SENT_AT: AtomicU64 = AtomicU64::new(0);

/// A task on CPU 2: sends CPU 1 a note, then keeps CPU 2's loop busy for 50 ms (waking itself on every poll, so CPU 2
/// never sleeps).
async fn note_then_stay_busy(_: usize) {
    BUSY_SENT_AT.store(time::now().as_nanos(), Ordering::Release);
    assert!(mesh::send(1, note_message()).is_ok());
    let end = time::now() + Duration::from_millis(50);
    while time::now() < end {
        yield_now().await;
    }
}

/// The doorbell a pass owes goes out when that pass ends, not when the core next sleeps: a note to a halted core from
/// a core that then stays busy for 50 ms is handled within 5 ms.
#[test_case]
fn a_busy_core_rings_the_doorbells_a_pass_owes_at_the_end_of_that_pass() {
    if cores() < 3 {
        return;
    }
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(1)), "CPU 1 never went to sleep");
    time::busy_wait(Duration::from_micros(300));
    let before = notes(1);
    assert_eq!(spawn_on(2, note_then_stay_busy, 0), Ok(()));
    assert!(spin_until(Duration::from_secs(1), || notes(1) > before), "CPU 1 never handled the note");
    let took = NOTES[1].at.load(Ordering::Relaxed).saturating_sub(BUSY_SENT_AT.load(Ordering::Acquire));
    info!("reactor: a note from a busy core was handled after {took} ns");
    assert!(took < ns(Duration::from_millis(5)), "the doorbell waited for the busy core to sleep ({took} ns)");
    // Let CPU 2's task finish before the next test.
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(2)), "CPU 2 never went idle");
}

// ---------------------------------------------------------------------------------------------------------------------
// Device polling (roadmap 4.2)

/// A device that counts its polls in a static and reports "worked" as configured.
struct CountingDevice {
    polls: &'static AtomicU64,
    worked: bool,
}

impl DevicePoll for CountingDevice {
    fn poll(&mut self) -> bool {
        bump_relaxed(self.polls);
        self.worked
    }
}

fn bump_relaxed(c: &AtomicU64) {
    c.store(c.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
}

static AP_DEVICE_POLLS: AtomicU64 = AtomicU64::new(0);

/// On the target core: installs a `CountingDevice` that never reports work (an idle NIC). Returns 0 on success.
fn install_idle_device(_: usize) -> u64 {
    let device = alloc::boxed::Box::new(CountingDevice { polls: &AP_DEVICE_POLLS, worked: false });
    match set_device_poll(DeviceSlot::Net, device) {
        Ok(()) => 0,
        Err(refused) => 1 + refused.error as u64,
    }
}

/// On the target core: removes its device. Returns 0 on success.
fn remove_device(_: usize) -> u64 {
    match take_device_poll(DeviceSlot::Net) {
        Ok(_) => 0,
        Err(e) => 1 + e as u64,
    }
}

/// A core with a device that cannot interrupt it (`DevicePoll::arm`'s default) polls it on every pass and never halts,
/// even when the device reports no work, while a core without one still sleeps; once the device is taken back, the core
/// sleeps again and the device is no longer polled.
#[test_case]
fn a_core_with_a_device_busy_polls_it_while_the_others_still_sleep() {
    if cores() < 3 {
        return;
    }
    let (dev_core, idle_core) = (1, 2);
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(dev_core)), "CPU {dev_core} never went to sleep");
    assert_eq!(run_on(dev_core, install_idle_device, 0), Ok(0), "install refused");
    // A second device on the same core is refused.
    assert_eq!(run_on(dev_core, install_idle_device, 0), Ok(1 + DevicePollError::Occupied as u64));
    // The reactor's count first: it is bumped right after each poll, so it trails the device's by at most one.
    let passes = device_polls(dev_core);
    let polls = AP_DEVICE_POLLS.load(Ordering::Relaxed);
    let halted = halts(dev_core);
    // Well past `IDLE_POLL` of passes with nothing to do: it would have slept long before 100 000 polls.
    let target = polls + 100_000;
    assert!(
        spin_until(Duration::from_secs(10), || AP_DEVICE_POLLS.load(Ordering::Relaxed) >= target),
        "the device was polled only {} times",
        AP_DEVICE_POLLS.load(Ordering::Relaxed) - polls
    );
    assert!(!is_sleeping(dev_core), "CPU {dev_core} sleeps with a device");
    assert_eq!(halts(dev_core), halted, "CPU {dev_core} halted with a device");
    assert!(device_polls(dev_core) + 1 >= passes + 100_000, "the reactor's count disagrees");
    // Another core is unaffected: it sleeps.
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(idle_core)), "CPU {idle_core} stopped sleeping");
    assert!(!polls_device(DeviceSlot::Net), "the BSP polls a device it was never given");

    assert_eq!(run_on(dev_core, remove_device, 0), Ok(0), "removal refused");
    assert_eq!(run_on(dev_core, remove_device, 0), Ok(1 + DevicePollError::NoDevice as u64));
    assert!(spin_until(Duration::from_secs(1), || is_sleeping(dev_core)), "CPU {dev_core} never slept again");
    let after = AP_DEVICE_POLLS.load(Ordering::Relaxed);
    // While it sleeps, nothing polls the device; a message wakes it for a pass, which still doesn't.
    let notes_before = notes(dev_core);
    assert!(mesh::send(dev_core, note_message()).is_ok());
    assert!(spin_until(Duration::from_secs(1), || notes(dev_core) > notes_before), "CPU {dev_core} lost a note");
    assert_eq!(AP_DEVICE_POLLS.load(Ordering::Relaxed), after, "a removed device was polled");
}

static BSP_DEVICE_POLLS: AtomicU64 = AtomicU64::new(0);
/// Results of the install and removal tried from inside `poll` (encoded `1 + error`, 0 = allowed).
static IN_POLL_RESULTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A device that, on its first poll, tries to install another device and to remove itself.
struct ReentrantDevice;

impl DevicePoll for ReentrantDevice {
    fn poll(&mut self) -> bool {
        if BSP_DEVICE_POLLS.load(Ordering::Relaxed) == 0 {
            let other = alloc::boxed::Box::new(CountingDevice { polls: &BSP_DEVICE_POLLS, worked: false });
            let set = match set_device_poll(DeviceSlot::Net, other) {
                Ok(()) => 0,
                Err(refused) => 1 + refused.error as u64,
            };
            let take = match take_device_poll(DeviceSlot::Net) {
                Ok(_) => 0,
                Err(e) => 1 + e as u64,
            };
            IN_POLL_RESULTS[0].store(set, Ordering::Relaxed);
            IN_POLL_RESULTS[1].store(take, Ordering::Relaxed);
        }
        bump_relaxed(&BSP_DEVICE_POLLS);
        true
    }
}

/// On the BSP, `block_on` polls the device while it runs, a timer still fires (the core busy-polls instead of
/// sleeping until the deadline), a device cannot change itself from inside its `poll`, and the errors are distinct.
#[test_case]
fn block_on_polls_the_bsps_device_and_a_poll_cannot_install_or_remove_one() {
    BSP_DEVICE_POLLS.store(0, Ordering::Relaxed);
    IN_POLL_RESULTS.iter().for_each(|r| r.store(u64::MAX, Ordering::Relaxed));
    assert_eq!(take_device_poll(DeviceSlot::Net).err(), Some(DevicePollError::NoDevice));
    assert!(set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(ReentrantDevice)).is_ok());
    assert!(polls_device(DeviceSlot::Net));
    let refused =
        set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(ReentrantDevice)).expect_err("a second device");
    assert_eq!(refused.error, DevicePollError::Occupied);
    // Not polled outside `block_on` (the BSP runs no loop).
    assert_eq!(BSP_DEVICE_POLLS.load(Ordering::Relaxed), 0);
    let start = time::now();
    block_on(sleep(Duration::from_millis(2)));
    let took = time::now() - start;
    assert!(took >= Duration::from_millis(2), "the timer fired early");
    let polls = BSP_DEVICE_POLLS.load(Ordering::Relaxed);
    assert!(polls >= 2, "the device was polled {polls} times in {took:?}");
    assert_eq!(IN_POLL_RESULTS[0].load(Ordering::Relaxed), 1 + DevicePollError::InPoll as u64);
    assert_eq!(IN_POLL_RESULTS[1].load(Ordering::Relaxed), 1 + DevicePollError::InPoll as u64);
    assert!(take_device_poll(DeviceSlot::Net).is_ok(), "the device was lost");
    assert!(!polls_device(DeviceSlot::Net));
    // After removal, `block_on` no longer polls it.
    block_on(sleep(Duration::from_millis(1)));
    assert_eq!(BSP_DEVICE_POLLS.load(Ordering::Relaxed), polls);
}

// ---------------------------------------------------------------------------------------------------------------------
// Adaptive idle (roadmap 4.3c, ADR 0009)

/// Work a synthetic device "received" (published by the test's core) and took (its owner core's `poll`).
static SYN_WORK: AtomicU64 = AtomicU64::new(0);
static SYN_TAKEN: AtomicU64 = AtomicU64::new(0);
/// The synthetic device's interrupt is armed (its owner is about to sleep or sleeps).
static SYN_ARMED: AtomicBool = AtomicBool::new(false);
static SYN_ARMS: AtomicU64 = AtomicU64::new(0);
/// Interrupts the "device" raised.
static SYN_RAISED: AtomicU64 = AtomicU64::new(0);
/// The synthetic device reports work on every pass (its core never arms it).
static SYN_BUSY: AtomicBool = AtomicBool::new(false);

/// A device like a NIC queue with an interrupt: work arrives from outside (another core stands in for the device),
/// `arm` enables the interrupt and fences, `has_pending` re-checks, `disarm` suppresses again.
struct SyntheticDevice;

impl DevicePoll for SyntheticDevice {
    fn poll(&mut self) -> bool {
        let work = SYN_WORK.load(Ordering::Acquire);
        if work == SYN_TAKEN.load(Ordering::Relaxed) {
            // `SYN_BUSY` (hardening tests): a device with work on every pass.
            return SYN_BUSY.load(Ordering::Relaxed);
        }
        SYN_TAKEN.store(work, Ordering::Release);
        true
    }

    fn arm(&mut self) -> DeviceSleep {
        SYN_ARMED.store(true, Ordering::Relaxed);
        // The driver's half of the store-buffering pair (as `SplitQueue::enable_interrupts`).
        core::sync::atomic::fence(Ordering::SeqCst);
        bump_relaxed(&SYN_ARMS);
        DeviceSleep::Until(None)
    }

    fn has_pending(&self) -> bool {
        SYN_WORK.load(Ordering::Acquire) != SYN_TAKEN.load(Ordering::Relaxed)
    }

    fn disarm(&mut self) {
        SYN_ARMED.store(false, Ordering::Relaxed);
    }
}

/// The device's side of a completion: publish the work, full fence (the locked add), then interrupt the owner if it
/// armed the interrupt (as QEMU's `virtio_should_notify` after `smp_mb`).
fn synthetic_arrival(apic: u32) {
    SYN_WORK.fetch_add(1, Ordering::SeqCst);
    if SYN_ARMED.load(Ordering::SeqCst) {
        SYN_RAISED.fetch_add(1, Ordering::Relaxed);
        // SAFETY: this core finished `per_cpu_init`; the closure does not re-enter `with_local_apic`; the target
        // handles `DEVICE_VECTOR` with an EOI.
        unsafe { with_local_apic(|lapic| lapic.send_ipi(apic, DEVICE_VECTOR)) };
    }
}

fn install_synthetic_device(_: usize) -> u64 {
    match set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(SyntheticDevice)) {
        Ok(()) => 0,
        Err(refused) => 1 + refused.error as u64,
    }
}

/// A small xorshift for delays (no dependency; the seed is the TSC, logged).
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// An idle core with a device that can interrupt it halts (it does not busy-poll), and work that arrives at any
/// moment around its arm point (random gaps after the last work was taken, most within ±20 µs of `IDLE_SPIN`: while
/// it still spins, while it arms and re-checks, while it halts) is always taken: no lost wake-up. The device interrupt
/// is what wakes it (no timer is armed: `Until(None)`, no task, no message).
#[test_case]
fn an_idle_core_with_an_interrupting_device_halts_and_never_misses_work() {
    let dev_core = 1;
    if cores() < 2 {
        return;
    }
    let apic = apic_id_of(dev_core).expect("CPU 1 has an APIC ID");
    SYN_WORK.store(0, Ordering::SeqCst);
    SYN_TAKEN.store(0, Ordering::SeqCst);
    SYN_ARMED.store(false, Ordering::SeqCst);
    let (halts0, wakes0, spurious0, arms0) =
        (halts(dev_core), device_wakes(dev_core), spurious_wakes(dev_core), SYN_ARMS.load(Ordering::Relaxed));
    let raised0 = SYN_RAISED.load(Ordering::Relaxed);
    assert_eq!(run_on(dev_core, install_synthetic_device, 0), Ok(0), "install refused");
    // Idle with a device: it arms and sleeps instead of polling.
    assert!(spin_until(Duration::from_secs(2), || is_sleeping(dev_core)), "CPU {dev_core} never slept with its device");
    assert!(SYN_ARMED.load(Ordering::SeqCst), "asleep without its device armed");
    let polls = device_polls(dev_core);
    time::busy_wait(Duration::from_millis(5));
    assert!(device_polls(dev_core) <= polls + 1, "a sleeping core kept polling its device");

    const ROUNDS: u64 = 1000;
    /// Half-width of the window around the arm point most rounds land in.
    const NEAR: u64 = 20_000;
    let mut seed = time::tsc::read() | 1;
    info!("reactor: lost-wake rounds, seed {seed:#x}");
    let spin = ns(IDLE_SPIN);
    let mut worst = 0;
    for round in 0..ROUNDS {
        // A quarter anywhere from at once to well into the halt; the rest within ±20 µs of the arm point.
        let r = xorshift(&mut seed);
        let gap = if r % 4 == 0 { r / 4 % (2 * spin) } else { spin - NEAR + r / 4 % (2 * NEAR) };
        time::busy_wait(Duration::from_nanos(gap));
        let sent = time::now();
        synthetic_arrival(apic);
        let want = round + 1;
        assert!(
            spin_until(Duration::from_secs(2), || SYN_TAKEN.load(Ordering::Acquire) >= want),
            "round {round} (gap {gap} ns): the work was never taken (armed {}, sleeping {})",
            SYN_ARMED.load(Ordering::SeqCst),
            is_sleeping(dev_core)
        );
        worst = worst.max((time::now() - sent).as_nanos() as u64);
    }
    assert_eq!(run_on(dev_core, remove_device, 0), Ok(0), "removal refused");
    let (halted, woke, spurious) =
        (halts(dev_core) - halts0, device_wakes(dev_core) - wakes0, spurious_wakes(dev_core) - spurious0);
    let raised = SYN_RAISED.load(Ordering::Relaxed) - raised0;
    info!(
        "reactor: {ROUNDS} arrivals around the arm point: {halted} halts, {woke} device wakes ({spurious} spurious), \
         {} arms, {raised} interrupts raised, worst {worst} ns to take",
        SYN_ARMS.load(Ordering::Relaxed) - arms0
    );
    assert!(halted > 0 && woke > 0, "the device never woke a halted core: the rounds tested nothing");
    assert!(raised > 0, "never interrupted");
    assert!(woke <= raised, "more device wakes than interrupts");
    assert!(!SYN_ARMED.load(Ordering::SeqCst), "left armed after its removal");
}

// ---------------------------------------------------------------------------------------------------------------------
// Hardening (test-engineer, roadmap 4.3c): the idle-spin boundary and busy cores, device deadlines already past,
// spurious device interrupts and their EOI, a doorbell and a device interrupt together. Every test installs its device
// on CPU 1 and takes it back before it ends; the statics are reset at the start of each test.

/// `PerCPU::device_irqs` of this core.
fn device_irqs_here(_: usize) -> u64 {
    // SAFETY: tests run on cores past `per_cpu_init`.
    unsafe { get_cpu_info() }.device_irqs.load(Ordering::Relaxed)
}

/// `PacedDevice` modes: work on every pass, once every `IDLE_SPIN / 4`, or never.
const PACE_BUSY: u64 = 0;
const PACE_GAPS: u64 = 1;
const PACE_IDLE: u64 = 2;
static PACE_MODE: AtomicU64 = AtomicU64::new(PACE_BUSY);
static PACE_POLLS: AtomicU64 = AtomicU64::new(0);
static PACE_WORKS: AtomicU64 = AtomicU64::new(0);
static PACE_ARMS: AtomicU64 = AtomicU64::new(0);
/// The shortest and the latest time from the device's last work to an `arm`, in ns.
static PACE_MIN_GAP: AtomicU64 = AtomicU64::new(u64::MAX);
static PACE_LAST_GAP: AtomicU64 = AtomicU64::new(0);

/// A device whose work comes as `PACE_MODE` says; every `arm` records how long after the last work it came.
struct PacedDevice {
    last_work: u64,
}

impl DevicePoll for PacedDevice {
    fn poll(&mut self) -> bool {
        bump_relaxed(&PACE_POLLS);
        let now = time::now().as_nanos();
        let work = match PACE_MODE.load(Ordering::Relaxed) {
            PACE_BUSY => true,
            PACE_GAPS => now.saturating_sub(self.last_work) >= ns(IDLE_SPIN) / 4,
            _ => false,
        };
        if work {
            self.last_work = now;
            bump_relaxed(&PACE_WORKS);
        }
        work
    }

    fn arm(&mut self) -> DeviceSleep {
        let gap = time::now().as_nanos().saturating_sub(self.last_work);
        PACE_MIN_GAP.fetch_min(gap, Ordering::Relaxed);
        PACE_LAST_GAP.store(gap, Ordering::Relaxed);
        bump_relaxed(&PACE_ARMS);
        // In `PACE_GAPS` the next work is due at a known moment (like a device's own timer): wake for it.
        let next = (PACE_MODE.load(Ordering::Relaxed) == PACE_GAPS)
            .then(|| time::Instant::from_nanos(self.last_work + ns(IDLE_SPIN) / 4));
        DeviceSleep::Until(next)
    }
}

fn install_paced_device(_: usize) -> u64 {
    match set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(PacedDevice { last_work: time::now().as_nanos() })) {
        Ok(()) => 0,
        Err(refused) => 1 + refused.error as u64,
    }
}

/// A core whose device has work on every pass never arms it and never halts; one whose work comes every
/// `IDLE_SPIN / 4` arms only after a vCPU stall (if ever); an idle one arms and sleeps. Every `arm` comes at least
/// `IDLE_SPIN` after the device's last work (the boundary: a core with a device spins `IDLE_SPIN`, not `IDLE_POLL`).
/// Robust to host preemption: a stalled vCPU only lengthens the gap the assertion bounds from below.
#[test_case]
fn a_busy_core_never_arms_its_device_and_an_idle_one_arms_only_idle_spin_after_its_last_work() {
    cores();
    let dev = 1;
    PACE_MODE.store(PACE_BUSY, Ordering::Relaxed);
    PACE_MIN_GAP.store(u64::MAX, Ordering::Relaxed);
    let window = Duration::from_nanos(20 * ns(IDLE_SPIN));
    assert_eq!(run_on(dev, install_paced_device, 0), Ok(0), "install refused");
    // After the install: the halt the call ended was counted before the call ran.
    let (arms0, halts0, polls0) = (PACE_ARMS.load(Ordering::Relaxed), halts(dev), PACE_POLLS.load(Ordering::Relaxed));
    time::busy_wait(window);
    let busy_polls = PACE_POLLS.load(Ordering::Relaxed) - polls0;
    assert!(busy_polls > 100, "the busy device was polled only {busy_polls} times");
    assert_eq!(PACE_ARMS.load(Ordering::Relaxed), arms0, "a core with work on every pass armed its device");
    assert_eq!(halts(dev), halts0, "a core with work on every pass halted");
    assert!(!is_sleeping(dev), "a busy core announced a sleep");

    let works0 = PACE_WORKS.load(Ordering::Relaxed);
    PACE_MODE.store(PACE_GAPS, Ordering::Relaxed);
    time::busy_wait(window);
    let gap_works = PACE_WORKS.load(Ordering::Relaxed) - works0;
    let gap_arms = PACE_ARMS.load(Ordering::Relaxed) - arms0;
    assert!(gap_works >= 10, "only {gap_works} works every IDLE_SPIN / 4");

    PACE_MODE.store(PACE_IDLE, Ordering::Relaxed);
    let arms1 = PACE_ARMS.load(Ordering::Relaxed);
    assert!(
        spin_until(Duration::from_secs(2), || PACE_ARMS.load(Ordering::Relaxed) > arms1 && is_sleeping(dev)),
        "an idle core with an interrupting device never armed it and slept"
    );
    assert_eq!(run_on(dev, remove_device, 0), Ok(0), "removal refused");
    let min = PACE_MIN_GAP.load(Ordering::Relaxed);
    info!(
        "reactor: idle spin {} ns: {busy_polls} busy polls without an arm; {gap_works} works every IDLE_SPIN/4 with \
         {gap_arms} arms; idle core armed {} ns after its last work; shortest gap to an arm {min} ns",
        ns(IDLE_SPIN),
        PACE_LAST_GAP.load(Ordering::Relaxed)
    );
    assert!(
        min >= ns(IDLE_SPIN),
        "a device was armed {min} ns after its last work (IDLE_SPIN is {} ns)",
        ns(IDLE_SPIN)
    );
}

/// `DueDevice` rounds in all, done, those whose deadline was past at `arm`, and of those the ones where the core
/// halted before the poll that served the deadline; the worst lateness (ns).
static DUE_TOTAL: AtomicU64 = AtomicU64::new(0);
static DUE_DONE: AtomicU64 = AtomicU64::new(0);
static DUE_PAST: AtomicU64 = AtomicU64::new(0);
static DUE_HALTED_PAST: AtomicU64 = AtomicU64::new(0);
static DUE_WORST_LATE: AtomicU64 = AtomicU64::new(0);

/// A device with its own deadlines (like smoltcp's retransmits): each round's deadline is set at the first `arm` after
/// the previous one was served, at a random point from 30 µs before to 60 µs after it, and served (work) by the first
/// poll at or after it. No input ever arrives: only the reactor's timer (or calling the sleep off) brings the poll.
struct DueDevice {
    seed: u64,
    due: Option<u64>,
    /// `halts` when an `arm` found the deadline already past.
    past_halts: Option<u64>,
}

impl DevicePoll for DueDevice {
    fn poll(&mut self) -> bool {
        let now = time::now().as_nanos();
        let Some(due) = self.due.filter(|&due| now >= due) else { return false };
        if self.past_halts.take().is_some_and(|h| h != halts(get_cpu_id())) {
            bump_relaxed(&DUE_HALTED_PAST);
        }
        DUE_WORST_LATE.fetch_max(now - due, Ordering::Relaxed);
        self.due = None;
        DUE_DONE.fetch_add(1, Ordering::Release);
        true
    }

    fn arm(&mut self) -> DeviceSleep {
        let now = time::now().as_nanos();
        if self.due.is_none() && DUE_DONE.load(Ordering::Relaxed) < DUE_TOTAL.load(Ordering::Relaxed) {
            self.due = Some((now + xorshift(&mut self.seed) % 90_000).saturating_sub(30_000));
        }
        if let Some(due) = self.due
            && due <= now
            && self.past_halts.is_none()
        {
            self.past_halts = Some(halts(get_cpu_id()));
            bump_relaxed(&DUE_PAST);
        }
        DeviceSleep::Until(self.due.map(time::Instant::from_nanos))
    }
}

fn install_due_device(seed: usize) -> u64 {
    match set_device_poll(
        DeviceSlot::Net,
        alloc::boxed::Box::new(DueDevice { seed: seed as u64 | 1, due: None, past_halts: None }),
    ) {
        Ok(()) => 0,
        Err(refused) => 1 + refused.error as u64,
    }
}

/// A device's deadline that is already past when its core would sleep calls the sleep off: the core does not halt
/// (not even briefly on a zero-delay timer) before the poll that serves it. A deadline just ahead arms the LAPIC timer
/// and the core wakes for it (nothing else wakes it: no input, no task, no timer). Once the device has no deadline
/// left, the core sleeps (it does not keep polling).
#[test_case]
fn a_device_deadline_already_past_calls_the_sleep_off_and_one_just_ahead_wakes_the_core() {
    cores();
    let dev = 1;
    const ROUNDS: u64 = 300;
    DUE_TOTAL.store(ROUNDS, Ordering::Relaxed);
    for c in [&DUE_DONE, &DUE_PAST, &DUE_HALTED_PAST, &DUE_WORST_LATE] {
        c.store(0, Ordering::Relaxed);
    }
    let seed = time::tsc::read();
    let halts0 = halts(dev);
    assert_eq!(run_on(dev, install_due_device, seed as usize), Ok(0), "install refused");
    for round in 0..ROUNDS {
        assert!(
            spin_until(Duration::from_secs(1), || DUE_DONE.load(Ordering::Acquire) > round),
            "round {round} (seed {seed:#x}): CPU {dev} slept through its device's deadline (sleeping {})",
            is_sleeping(dev)
        );
    }
    // No deadline left: it sleeps.
    assert!(spin_until(Duration::from_secs(2), || is_sleeping(dev)), "CPU {dev} kept polling with nothing due");
    assert_eq!(run_on(dev, remove_device, 0), Ok(0), "removal refused");
    let (past, halted_past) = (DUE_PAST.load(Ordering::Relaxed), DUE_HALTED_PAST.load(Ordering::Relaxed));
    let halted = halts(dev) - halts0;
    info!(
        "reactor: {ROUNDS} device deadlines (seed {seed:#x}): {past} already past at arm, {halted} halts, worst {} ns \
         late",
        DUE_WORST_LATE.load(Ordering::Relaxed)
    );
    assert!(past > 0, "no deadline was past at arm: the call-off path was not exercised");
    assert!(halted > 0, "no deadline ahead was slept for");
    assert_eq!(halted_past, 0, "the core halted with its device's deadline already past ({past} such rounds)");
}

/// What `CallOffDevice::arm` answers: 0 a deadline long past, 1 `Busy`, 2 `Poll`, 3 `Until(None)`.
static CALLOFF_MODE: AtomicU64 = AtomicU64::new(3);
/// `CallOffDevice`: armed now (between `arm` and `disarm`), polls that found it armed, polls since the last `arm`, the
/// most of those before an `arm` in mode 0 (after the first), and arms in all.
static CALLOFF_ARMED: AtomicBool = AtomicBool::new(false);
static CALLOFF_POLLED_ARMED: AtomicU64 = AtomicU64::new(0);
static CALLOFF_POLLS: AtomicU64 = AtomicU64::new(0);
static CALLOFF_MAX_POLLS: AtomicU64 = AtomicU64::new(0);
static CALLOFF_ARMS: AtomicU64 = AtomicU64::new(0);

/// A device that never has work and answers `arm` as `CALLOFF_MODE` says, recording whether `poll` ever runs armed.
struct CallOffDevice;

impl DevicePoll for CallOffDevice {
    fn poll(&mut self) -> bool {
        if CALLOFF_ARMED.load(Ordering::Relaxed) {
            bump_relaxed(&CALLOFF_POLLED_ARMED);
        }
        bump_relaxed(&CALLOFF_POLLS);
        false
    }

    fn arm(&mut self) -> DeviceSleep {
        let polls = CALLOFF_POLLS.swap(0, Ordering::Relaxed);
        let arms = CALLOFF_ARMS.load(Ordering::Relaxed);
        CALLOFF_ARMS.store(arms + 1, Ordering::Release);
        match CALLOFF_MODE.load(Ordering::Acquire) {
            0 => {
                if arms > 0 {
                    CALLOFF_MAX_POLLS.fetch_max(polls, Ordering::Relaxed);
                }
                CALLOFF_ARMED.store(true, Ordering::Relaxed);
                DeviceSleep::Until(Some(time::Instant::from_nanos(1)))
            }
            1 => DeviceSleep::Busy,
            2 => DeviceSleep::Poll,
            _ => {
                CALLOFF_ARMED.store(true, Ordering::Relaxed);
                DeviceSleep::Until(None)
            }
        }
    }

    fn disarm(&mut self) {
        CALLOFF_ARMED.store(false, Ordering::Relaxed);
    }
}

fn install_calloff_device(_: usize) -> u64 {
    match set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(CallOffDevice)) {
        Ok(()) => 0,
        Err(refused) => 1 + refused.error as u64,
    }
}

/// Each reason a sleep is called off is counted (`sleep_calloffs`): a device deadline already past (the device is
/// disarmed again before its next poll, the core never halts, and the sleep is tried again after one pass, not after a
/// fresh `IDLE_SPIN`), a device with work (`Busy`) and one that cannot arm (`Poll`, the core keeps polling); with no
/// deadline the core sleeps.
#[test_case]
fn every_called_off_sleep_is_counted_and_a_past_deadline_retries_after_one_pass() {
    cores();
    let dev = 1;
    CALLOFF_MODE.store(3, Ordering::SeqCst);
    for c in [&CALLOFF_POLLED_ARMED, &CALLOFF_POLLS, &CALLOFF_MAX_POLLS, &CALLOFF_ARMS] {
        c.store(0, Ordering::SeqCst);
    }
    CALLOFF_ARMED.store(false, Ordering::SeqCst);
    assert_eq!(run_on(dev, install_calloff_device, 0), Ok(0), "install refused");
    assert!(spin_until(Duration::from_secs(2), || is_sleeping(dev)), "CPU {dev} did not sleep with no deadline");
    let mut prev = sleep_calloffs(dev);

    // A deadline long past: called off at every attempt, one pass apart.
    CALLOFF_ARMS.store(0, Ordering::SeqCst);
    CALLOFF_MODE.store(0, Ordering::SeqCst);
    // Wake it (a call is work: the next arm comes after a fresh idle spin, then the past ones one pass apart).
    assert_eq!(run_on(dev, |_| 0, 0), Ok(0));
    const PAST: u64 = 200;
    assert!(
        spin_until(Duration::from_secs(2), || CALLOFF_ARMS.load(Ordering::Acquire) > PAST),
        "CPU {dev} armed {} times in 2 s with a past deadline",
        CALLOFF_ARMS.load(Ordering::Relaxed)
    );
    let halts0 = halts(dev);
    let arms0 = CALLOFF_ARMS.load(Ordering::Acquire);
    time::busy_wait(Duration::from_millis(5));
    let (arms, halted) = (CALLOFF_ARMS.load(Ordering::Acquire) - arms0, halts(dev) - halts0);
    let c = sleep_calloffs(dev);
    let max_polls = CALLOFF_MAX_POLLS.load(Ordering::Relaxed);
    let past = c.past_deadline - prev.past_deadline;
    prev = c;

    // `Busy` and `Poll`: called off (after each idle spin), counted.
    CALLOFF_MODE.store(1, Ordering::SeqCst);
    let busy = spin_until(Duration::from_secs(1), || sleep_calloffs(dev).busy > prev.busy + 2);
    CALLOFF_MODE.store(2, Ordering::SeqCst);
    let poll = spin_until(Duration::from_secs(1), || sleep_calloffs(dev).cannot_arm > prev.cannot_arm + 2);
    CALLOFF_MODE.store(3, Ordering::SeqCst);
    let slept = spin_until(Duration::from_secs(2), || is_sleeping(dev));
    assert_eq!(run_on(dev, remove_device, 0), Ok(0), "removal refused");
    info!(
        "reactor: past-deadline call-offs: {arms} arms and {halted} halts in 5 ms, at most {max_polls} polls between \
         two; {:?}",
        sleep_calloffs(dev)
    );
    assert_eq!(CALLOFF_POLLED_ARMED.load(Ordering::Relaxed), 0, "the device was polled armed (not disarmed)");
    assert!(past > PAST, "{past} past-deadline call-offs counted for more than {PAST} arms");
    assert_eq!(halted, 0, "CPU {dev} halted with its device's deadline past");
    assert!(max_polls <= 2, "{max_polls} passes between two arms after a past-deadline call-off (a fresh idle spin)");
    assert!(arms > 10, "only {arms} arms in 5 ms: the past-deadline sleep is not retried after one pass");
    assert!(busy, "`Busy` call-offs not counted: {:?}", sleep_calloffs(dev));
    assert!(poll, "`Poll` call-offs not counted: {:?}", sleep_calloffs(dev));
    assert!(slept, "CPU {dev} did not sleep again with no deadline");
}

/// `StorageDevice`: what `arm` answers (0 `Until(None)`, 1 `Busy`, 2 `Until(None)` with `has_pending` true, 3
/// `Until(now + 2 ms)`), and its polls.
static STORAGE_MODE: AtomicU64 = AtomicU64::new(0);
static STORAGE_POLLS: AtomicU64 = AtomicU64::new(0);
/// `StorageDevice`: armed now, polls that found it armed, and `time::now()` (ns) at its last `arm`.
static STORAGE_ARMED: AtomicBool = AtomicBool::new(false);
static STORAGE_POLLED_ARMED: AtomicU64 = AtomicU64::new(0);
static STORAGE_LAST_ARM: AtomicU64 = AtomicU64::new(0);

/// A second device on the same core, in the storage slot.
struct StorageDevice;

impl DevicePoll for StorageDevice {
    fn poll(&mut self) -> bool {
        if STORAGE_ARMED.load(Ordering::Relaxed) {
            bump_relaxed(&STORAGE_POLLED_ARMED);
        }
        bump_relaxed(&STORAGE_POLLS);
        false
    }

    fn arm(&mut self) -> DeviceSleep {
        STORAGE_LAST_ARM.store(time::now().as_nanos(), Ordering::Release);
        let mode = STORAGE_MODE.load(Ordering::Acquire);
        if mode != 1 {
            STORAGE_ARMED.store(true, Ordering::Relaxed);
        }
        match mode {
            1 => DeviceSleep::Busy,
            3 => DeviceSleep::Until(Some(time::now() + Duration::from_millis(2))),
            _ => DeviceSleep::Until(None),
        }
    }

    fn has_pending(&self) -> bool {
        STORAGE_MODE.load(Ordering::Acquire) == 2
    }

    fn disarm(&mut self) {
        STORAGE_ARMED.store(false, Ordering::Relaxed);
    }
}

/// On the target core: a `CallOffDevice` (mode 3: arms, no deadline) in the net slot and a `StorageDevice` in the
/// storage slot. 0 on success; then 1 + the error of a second storage device (it must be `Occupied`).
fn install_two_devices(_: usize) -> u64 {
    if set_device_poll(DeviceSlot::Net, alloc::boxed::Box::new(CallOffDevice)).is_err()
        || set_device_poll(DeviceSlot::Storage, alloc::boxed::Box::new(StorageDevice)).is_err()
    {
        return u64::MAX;
    }
    match set_device_poll(DeviceSlot::Storage, alloc::boxed::Box::new(StorageDevice)) {
        Ok(()) => u64::MAX,
        Err(refused) => 1 + refused.error as u64,
    }
}

/// Two devices on one core (one per `DeviceSlot`): both are polled every pass; each slot refuses a second device on
/// its own; the core sleeps only if both arm, storage first: a `Busy` storage device calls the sleep off before the
/// net device is armed, a `Busy` net device disarms the storage device again before the next poll; neither may have
/// work pending; the earliest device deadline ends the sleep; taking one device back leaves the other.
#[test_case]
fn two_device_slots_on_one_core_are_polled_and_armed_together() {
    cores();
    let dev = 1;
    CALLOFF_MODE.store(3, Ordering::SeqCst);
    STORAGE_MODE.store(0, Ordering::SeqCst);
    for c in [&CALLOFF_POLLED_ARMED, &CALLOFF_POLLS, &CALLOFF_ARMS, &STORAGE_POLLS, &STORAGE_POLLED_ARMED] {
        c.store(0, Ordering::SeqCst);
    }
    CALLOFF_ARMED.store(false, Ordering::SeqCst);
    STORAGE_ARMED.store(false, Ordering::SeqCst);
    assert_eq!(run_on(dev, install_two_devices, 0), Ok(1 + DevicePollError::Occupied as u64));
    // Both polled (a call is a pass).
    for _ in 0..3 {
        assert_eq!(run_on(dev, |_| 0, 0), Ok(0));
    }
    assert!(spin_until(Duration::from_secs(2), || is_sleeping(dev)), "CPU {dev} did not sleep with both armed");
    // (`CallOffDevice::arm` resets its poll count: its arms show it took part.)
    assert!(CALLOFF_ARMS.load(Ordering::Relaxed) > 0 && STORAGE_POLLS.load(Ordering::Relaxed) > 0, "not both used");

    // The storage device is busy: called off before the net device is armed.
    let prev = sleep_calloffs(dev);
    let halted = halts(dev);
    STORAGE_MODE.store(1, Ordering::SeqCst);
    assert_eq!(run_on(dev, |_| 0, 0), Ok(0));
    let net_arms = CALLOFF_ARMS.load(Ordering::Acquire);
    let busy = spin_until(Duration::from_secs(2), || sleep_calloffs(dev).busy > prev.busy + 3);
    let net_armed_while_busy = CALLOFF_ARMS.load(Ordering::Acquire) - net_arms;
    // The net device is busy: called off, the storage device (armed first) disarmed again.
    let prev_net = sleep_calloffs(dev);
    STORAGE_MODE.store(0, Ordering::SeqCst);
    CALLOFF_MODE.store(1, Ordering::SeqCst);
    let net_busy = spin_until(Duration::from_secs(2), || sleep_calloffs(dev).busy > prev_net.busy + 3);
    CALLOFF_MODE.store(3, Ordering::SeqCst);
    let halted_busy = halts(dev) - halted;
    // Work pending in the second device: called off as work.
    STORAGE_MODE.store(2, Ordering::SeqCst);
    let pending = spin_until(Duration::from_secs(2), || sleep_calloffs(dev).work > prev.work + 3);
    let halted_pending = halts(dev) - halted - halted_busy;
    // The second device's deadline wakes the core again and again (the first has none).
    STORAGE_MODE.store(3, Ordering::SeqCst);
    let before = halts(dev);
    let timed = spin_until(Duration::from_secs(5), || halts(dev) > before + 5);
    // Taking the net device back leaves the storage device polled. Its 2 ms deadline (still mode 3) keeps waking the
    // core: a single call is no proof, since it may be answered after its pass's device poll, and with no deadline
    // the core could sleep right after it.
    assert_eq!(run_on(dev, remove_device, 0), Ok(0), "removal refused");
    let polls = STORAGE_POLLS.load(Ordering::Relaxed);
    let still_polled = spin_until(Duration::from_secs(2), || STORAGE_POLLS.load(Ordering::Relaxed) > polls + 2);
    STORAGE_MODE.store(0, Ordering::SeqCst);
    let removed = run_on(dev, |_| u64::from(take_device_poll(DeviceSlot::Storage).is_ok()), 0);
    assert_eq!(removed, Ok(1), "storage device lost");
    assert!(busy, "a busy storage device did not call the sleep off: {:?}", sleep_calloffs(dev));
    assert_eq!(net_armed_while_busy, 0, "the net device was armed although the storage device was busy");
    assert!(net_busy, "a busy net device did not call the sleep off: {:?}", sleep_calloffs(dev));
    assert!(halted_busy <= 1, "CPU {dev} halted {halted_busy} times with a busy device");
    assert_eq!(CALLOFF_POLLED_ARMED.load(Ordering::Relaxed), 0, "the net device was polled armed (not disarmed)");
    assert_eq!(STORAGE_POLLED_ARMED.load(Ordering::Relaxed), 0, "the storage device was polled armed (not disarmed)");
    assert!(pending, "a second device with work did not call the sleep off: {:?}", sleep_calloffs(dev));
    assert!(halted_pending <= 1, "CPU {dev} halted {halted_pending} times with work pending");
    assert!(timed, "the second device's deadline did not wake the core");
    assert!(still_polled, "removing the net device stopped the storage device's polls");
}

/// Spurious device interrupts (no work) on a sleeping core each wake it once, are counted (`device_wakes` and
/// `spurious_wakes`), and it goes back to sleep; the second arriving at all shows the handler's EOI (a missing EOI
/// blocks every later interrupt of its priority class). One arriving while the core is awake and its device disarmed
/// is only counted (`device_irqs`), not a wake. Work afterwards is still taken.
#[test_case]
fn spurious_device_interrupts_are_counted_harmless_and_each_one_is_acknowledged() {
    cores();
    let dev = 1;
    let apic = apic_id_of(dev).expect("CPU 1 has an APIC ID");
    SYN_WORK.store(0, Ordering::SeqCst);
    SYN_TAKEN.store(0, Ordering::SeqCst);
    SYN_ARMED.store(false, Ordering::SeqCst);
    SYN_BUSY.store(false, Ordering::SeqCst);
    let send = || {
        // SAFETY: this core finished `per_cpu_init`; the closure does not re-enter `with_local_apic`; CPU 1 handles
        // `DEVICE_VECTOR` (count and EOI).
        unsafe { with_local_apic(|lapic| lapic.send_ipi(apic, DEVICE_VECTOR)) };
    };
    let asleep = || is_sleeping(dev) && SYN_ARMED.load(Ordering::SeqCst);
    assert_eq!(run_on(dev, install_synthetic_device, 0), Ok(0), "install refused");
    let irqs0 = run_on(dev, device_irqs_here, 0).expect("call failed");
    let (wakes0, spurious0) = (device_wakes(dev), spurious_wakes(dev));
    for k in 1..=2 {
        assert!(spin_until(Duration::from_secs(2), asleep), "CPU {dev} did not sleep armed before interrupt {k}");
        send();
        assert!(
            spin_until(Duration::from_secs(1), || device_wakes(dev) >= wakes0 + k),
            "spurious device interrupt {k} did not wake CPU {dev} (after the first: a missing EOI)"
        );
        assert!(
            spin_until(Duration::from_secs(1), || spurious_wakes(dev) >= spurious0 + k),
            "spurious device interrupt {k} was not counted as spurious"
        );
    }
    // Real work after them still wakes it. (The sleep flag goes up before the re-check: work published right then is
    // found by it and the sleep called off, no wake. A short wait puts the arrival in the `hlt` in all but a stalled
    // vCPU's case, hence the range for `device_wakes` below.)
    assert!(spin_until(Duration::from_secs(2), asleep), "CPU {dev} did not sleep again after spurious interrupts");
    time::busy_wait(Duration::from_micros(200));
    synthetic_arrival(apic);
    assert!(spin_until(Duration::from_secs(1), || SYN_TAKEN.load(Ordering::Acquire) >= 1), "work lost after them");
    // Awake and disarmed (the device busy: never armed again): an interrupt is only counted.
    SYN_BUSY.store(true, Ordering::SeqCst);
    time::busy_wait(Duration::from_nanos(3 * ns(IDLE_SPIN)));
    assert!(!SYN_ARMED.load(Ordering::SeqCst) && !is_sleeping(dev), "a busy core armed its device");
    let wakes_busy = device_wakes(dev);
    send();
    time::busy_wait(Duration::from_millis(1));
    let irqs = run_on(dev, device_irqs_here, 0).expect("call failed (a missing EOI blocks the call IPI)") - irqs0;
    assert_eq!(device_wakes(dev), wakes_busy, "an interrupt on an awake core counted as a wake");
    SYN_BUSY.store(false, Ordering::SeqCst);
    assert!(spin_until(Duration::from_secs(2), asleep), "CPU {dev} did not sleep again after its busy phase");
    time::busy_wait(Duration::from_micros(200));
    synthetic_arrival(apic);
    assert!(spin_until(Duration::from_secs(1), || SYN_TAKEN.load(Ordering::Acquire) >= 2), "work lost at the end");
    assert_eq!(run_on(dev, remove_device, 0), Ok(0), "removal refused");
    let (wakes, spurious) = (device_wakes(dev) - wakes0, spurious_wakes(dev) - spurious0);
    info!("reactor: spurious device interrupts: {irqs} handled, {wakes} device wakes, {spurious} spurious");
    assert_eq!(irqs, 4, "device interrupts handled on CPU {dev} (2 spurious, 1 work, 1 while awake)");
    assert_eq!(spurious, 2, "spurious wakes");
    assert!((2..=4).contains(&wakes), "{wakes} device wakes (2 spurious, up to 2 for work)");
}

/// Round handshake of the device side (a task on CPU 2) in the next test: fire round `GO` at `AT` (ns).
static TOGETHER_GO: AtomicU64 = AtomicU64::new(0);
static TOGETHER_AT: AtomicU64 = AtomicU64::new(0);
static TOGETHER_FIRED: AtomicU64 = AtomicU64::new(0);

/// On CPU 2 (blocks its reactor for the whole test): the "device" completing work for CPU 1 at the moment the BSP
/// names, round after round.
async fn together_device(rounds: usize) {
    let apic = apic_id_of(1).expect("CPU 1 has an APIC ID");
    for r in 1..=rounds as u64 {
        while TOGETHER_GO.load(Ordering::Acquire) < r {
            core::hint::spin_loop();
        }
        let at = TOGETHER_AT.load(Ordering::Relaxed);
        while time::now().as_nanos() < at {
            core::hint::spin_loop();
        }
        synthetic_arrival(apic);
        TOGETHER_FIRED.store(r, Ordering::Release);
    }
}

/// A mesh message (doorbell IPI) and a device interrupt reaching CPU 1 at the same moment (within ±2 µs; device side
/// on CPU 2, message from the BSP), with CPU 1 asleep (even rounds) or anywhere around its arm point (odd rounds):
/// both pieces of work are always taken, whichever interrupt ends the `hlt`.
#[test_case]
fn a_doorbell_and_a_device_interrupt_arriving_together_both_get_their_work_taken() {
    if cores() < 3 {
        return;
    }
    let dev = 1;
    const ROUNDS: u64 = 300;
    SYN_WORK.store(0, Ordering::SeqCst);
    SYN_TAKEN.store(0, Ordering::SeqCst);
    SYN_ARMED.store(false, Ordering::SeqCst);
    SYN_BUSY.store(false, Ordering::SeqCst);
    TOGETHER_GO.store(0, Ordering::SeqCst);
    TOGETHER_FIRED.store(0, Ordering::SeqCst);
    let (halts0, wakes0, notes0) = (halts(dev), device_wakes(dev), notes(dev));
    assert_eq!(run_on(dev, install_synthetic_device, 0), Ok(0), "install refused");
    assert_eq!(spawn_on(2, together_device, ROUNDS as usize), Ok(()));
    let mut seed = time::tsc::read() | 1;
    info!("reactor: doorbell + device rounds, seed {seed:#x}");
    let spin = ns(IDLE_SPIN);
    let mut asleep_rounds = 0;
    for r in 1..=ROUNDS {
        if r % 2 == 0 {
            assert!(
                spin_until(Duration::from_secs(2), || is_sleeping(dev) && SYN_ARMED.load(Ordering::SeqCst)),
                "round {r}: CPU {dev} never slept armed"
            );
        } else {
            time::busy_wait(Duration::from_nanos(xorshift(&mut seed) % (spin + spin / 4)));
        }
        asleep_rounds += u64::from(is_sleeping(dev));
        let at = time::now().as_nanos() + 20_000;
        let bsp_at = (at + xorshift(&mut seed) % 4_000).saturating_sub(2_000);
        TOGETHER_AT.store(at, Ordering::Relaxed);
        TOGETHER_GO.store(r, Ordering::Release);
        while time::now().as_nanos() < bsp_at {
            core::hint::spin_loop();
        }
        assert!(mesh::send(dev, note_message()).is_ok(), "send failed");
        assert!(
            spin_until(Duration::from_secs(1), || TOGETHER_FIRED.load(Ordering::Acquire) >= r
                && SYN_TAKEN.load(Ordering::Acquire) >= r
                && notes(dev) >= notes0 + r),
            "round {r}: lost work (device fired {}, taken {}, notes {} of {r})",
            TOGETHER_FIRED.load(Ordering::Acquire),
            SYN_TAKEN.load(Ordering::Acquire),
            notes(dev) - notes0
        );
    }
    assert_eq!(run_on(dev, remove_device, 0), Ok(0), "removal refused");
    let (halted, woke) = (halts(dev) - halts0, device_wakes(dev) - wakes0);
    info!(
        "reactor: {ROUNDS} doorbell + device rounds: {asleep_rounds} found CPU {dev} asleep, {halted} halts, {woke} \
           device wakes"
    );
    assert!(asleep_rounds >= ROUNDS / 2, "only {asleep_rounds} rounds found CPU {dev} asleep");
    assert!(woke > 0, "no round woke CPU {dev} by its device");
}

/// Only a network device stretches the idle spin to `IDLE_SPIN` (`spins_long`): a core whose only device is storage
/// (no interrupt, nothing to answer fast) arms it and sleeps after `IDLE_POLL`, like a core without devices.
#[test_case]
fn a_storage_only_core_sleeps_after_the_short_idle_poll() {
    use super::spins_long;
    assert!(!spins_long(0));
    assert!(!spins_long(DeviceSlot::Storage.bit()));
    assert!(spins_long(DeviceSlot::Net.bit()));
    assert!(spins_long(DeviceSlot::Net.bit() | DeviceSlot::Storage.bit()));
    cores();
    let dev = 1;
    STORAGE_MODE.store(0, Ordering::SeqCst);
    fn install(_: usize) -> u64 {
        u64::from(set_device_poll(DeviceSlot::Storage, alloc::boxed::Box::new(StorageDevice)).is_ok())
    }
    assert_eq!(run_on(dev, install, 0), Ok(1), "install refused");
    // From a call (the last work) to the next arm: the idle period plus the wakeup; the smallest of a few rounds.
    let mut best = u64::MAX;
    for _ in 0..8 {
        assert!(spin_until(Duration::from_secs(2), || is_sleeping(dev)), "CPU {dev} did not sleep");
        let t0 = time::now().as_nanos();
        assert_eq!(run_on(dev, |_| 0, 0), Ok(0));
        assert!(
            spin_until(Duration::from_secs(2), || STORAGE_LAST_ARM.load(Ordering::Acquire) > t0),
            "CPU {dev} never armed its storage device again"
        );
        best = best.min(STORAGE_LAST_ARM.load(Ordering::Acquire) - t0);
    }
    let removed = run_on(dev, |_| u64::from(take_device_poll(DeviceSlot::Storage).is_ok()), 0);
    assert_eq!(removed, Ok(1), "storage device lost");
    info!("reactor: storage-only core armed {best} ns after its last work (IDLE_POLL {} ns)", ns(super::IDLE_POLL));
    assert!(best >= ns(super::IDLE_POLL), "armed {best} ns after the last work, before IDLE_POLL");
    assert!(best < ns(IDLE_SPIN) * 3 / 4, "armed {best} ns after the last work: the long IDLE_SPIN, not IDLE_POLL");
}

// ---------------------------------------------------------------------------------------------------------------------
// The cached time (`now_ms`, ADR 0013 "One clock per core")

/// On the calling core, inside its loop. Two tasks polled in one pass see one cached time, though the first spends
/// 3 ms in its poll; in the next pass it is at least those 3 ms later (a pass reads the clock at its top). After a
/// `sleep` it is not before the sleep's deadline (the timers and the cached time share the pass's reading). Over many
/// passes it never goes back and is never ahead of the clock. Returns how far it moved, in ms.
fn now_ms_passes_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let first: Rc<Cell<(u64, u64, u64)>> = Rc::default();
    let second: Rc<Cell<u64>> = Rc::default();
    let moved: Rc<Cell<u64>> = Rc::default();
    let done = Countdown::new(2);
    {
        let (first, moved, done) = (first.clone(), moved.clone(), done.clone());
        let task = async move {
            let a = now_ms();
            time::busy_wait(Duration::from_millis(3));
            let b = now_ms();
            next_turn().await;
            first.set((a, b, now_ms()));
            let mut prev = now_ms();
            for round in 0..20 {
                let deadline = time::now() + Duration::from_micros(500);
                sleep_until(deadline).await;
                let now = now_ms();
                assert!(now >= prev, "CPU {me}: the cached time went back in round {round}: {prev} -> {now}");
                assert!(now >= wall_ms_at(deadline), "CPU {me}: a timer fired before the cached time reached it");
                assert!(now <= wall_ms(), "CPU {me}: the cached time {now} is ahead of the clock");
                prev = now;
            }
            moved.set(prev - a);
            done.done();
        };
        assert!(spawn(task).is_ok());
    }
    {
        let (second, done) = (second.clone(), done.clone());
        let task = async move {
            second.set(now_ms());
            done.done();
        };
        assert!(spawn(task).is_ok());
    }
    block_on(done.wait());
    let (a, b, c) = first.get();
    assert!(a != 0, "CPU {me}: the cached time is 0");
    assert_eq!(a, b, "CPU {me}: the cached time changed within one poll");
    assert_eq!(second.get(), a, "CPU {me}: two tasks polled in one pass saw different times");
    assert!(c >= a + 3, "CPU {me}: the pass after a 3 ms poll saw {c}, the one before {a}");
    // 20 sleeps of 0.5 ms after the 3 ms, each judged by a pass's reading: no less than 13 ms.
    assert!(moved.get() >= 13, "CPU {me}: the cached time moved {} ms over 13 ms of passes", moved.get());
    moved.get()
}

#[test_case]
fn now_ms_is_one_value_per_pass_moves_between_passes_and_never_goes_back_on_every_core() {
    let mut cores_done = 0;
    let mut most = 0;
    run_on_all(now_ms_passes_here, 0, |_, moved| {
        cores_done += 1;
        most = most.max(moved);
    })
    .expect("run_on_all failed");
    assert_eq!(cores_done, cores());
    info!("reactor: the cached time moved at most {most} ms over 13 ms of passes on a core");
}

fn now_ms_here(_: usize) -> u64 {
    now_ms()
}

/// Every core's cached time is the wall clock of the pass that reads it: a call that wakes a core out of a long sleep
/// sees a time from after the wake (the pass reads the clock before it serves the call), within the boot CPU's clock
/// just before and after the call. The slack after the call covers the cores' TSC difference and the rounding to
/// milliseconds (the AP read its clock before the call returned). The slack before it is wider: an AP that was awake
/// reads its clock at the top of the pass and serves the call later in it, and on a loaded host its vCPU can be away
/// in between; a time cached before the sleep is 50 ms old, twice that slack.
#[test_case]
fn now_ms_of_every_core_is_fresh_when_a_call_ends_its_sleep() {
    const SLACK_MS: u64 = 5;
    const EARLY_SLACK_MS: u64 = 25;
    let n = cores();
    for ap in 1..n {
        assert!(spin_until(Duration::from_secs(2), || is_sleeping(ap)), "CPU {ap} never went to sleep");
    }
    // Long enough that a time cached before the sleep would be far outside the slack.
    time::busy_wait(Duration::from_millis(50));
    let mut slept = 0;
    for ap in 1..n {
        slept += usize::from(is_sleeping(ap));
        let before = wall_ms();
        let cached = run_on(ap, now_ms_here, 0).expect("run_on");
        let after = wall_ms();
        assert!(
            cached + EARLY_SLACK_MS >= before && cached <= after + SLACK_MS,
            "CPU {ap}'s cached time {cached} is outside the clock around the call ({before}..={after})"
        );
    }
    assert!(slept >= 1, "no AP was asleep before its call: nothing checked the wake");
    // The boot CPU, inside its loop: its own clock, so no slack.
    let before = wall_ms();
    let cached = block_on(async {
        next_turn().await;
        now_ms()
    });
    let after = wall_ms();
    assert!((before..=after).contains(&cached), "the BSP's cached time {cached} is outside {before}..={after}");
}

static NOW_SIGNAL: Signal = Signal::new();

/// On an AP: once the boot CPU's `block_on` future waits on `NOW_SIGNAL`, fires it 100 ms later.
async fn fire_now_signal_later(_: usize) {
    let deadline = time::now() + Duration::from_secs(10);
    while !NOW_SIGNAL.registered() {
        assert!(time::now() < deadline, "the boot CPU never waited on the signal");
        sleep(Duration::from_micros(200)).await;
    }
    sleep(Duration::from_millis(100)).await;
    NOW_SIGNAL.fire();
}

/// `block_on` polls its future outside the passes, so it refreshes the cached time before each poll: before the first
/// (no pass has run on the boot CPU since the last `block_on`), and after a sleep that a remote wake of the future
/// ended (no pass runs between the `hlt` and the poll). Outside `block_on` the boot CPU's cached time stands still
/// until `refresh_now`.
#[test_case]
fn block_on_refreshes_now_ms_before_its_first_poll_and_after_a_remote_wake_ends_a_sleep() {
    cores();
    let me = get_cpu_id();
    let stale = now_ms();
    assert!(stale != 0);
    time::busy_wait(Duration::from_millis(5));
    assert_eq!(now_ms(), stale, "the cached time moved without a pass");
    assert!(stale + 5 <= wall_ms(), "a 5 ms wait left the clock at {}, the cached time at {stale}", wall_ms());
    let before = wall_ms();
    let first = block_on(async { now_ms() });
    let after = wall_ms();
    assert!((before..=after).contains(&first), "block_on's first poll saw {first}, the clock {before}..={after}");

    time::busy_wait(Duration::from_millis(5));
    let before = wall_ms();
    let refreshed = refresh_now();
    assert!(refreshed >= before && refreshed <= wall_ms(), "refresh_now gave {refreshed}, the clock was {before}");
    assert_eq!(now_ms(), refreshed);

    // The remote wake: an AP's task fires the signal 100 ms after this core's future began to wait, by which time
    // this core sleeps in `hlt`.
    let halted = halts(me);
    assert_eq!(spawn_on(1, fire_now_signal_later, 0), Ok(()));
    let (waiting, woken, clock) = block_on(async {
        let waiting = now_ms();
        NOW_SIGNAL.next().await;
        (waiting, now_ms(), wall_ms())
    });
    assert!(woken >= waiting + 100, "woken 100 ms later, the future saw {woken} after {waiting}");
    assert!(woken <= clock, "the cached time {woken} is ahead of the clock {clock}");
    assert!(halts(me) > halted, "the boot CPU did not sleep while it waited: the wake did not end a sleep");
}

/// In a `run_on` body on an AP (served at the top of a pass): a `block_on` there runs nested passes, and each reads
/// the clock itself. A task that sleeps 10 ms in them sees the cached time at least 10 ms past the body's.
fn now_ms_nested_here(_: usize) -> u64 {
    let me = get_cpu_id();
    // Read afresh: a body's time that happened to be stale would hide passes that do not read the clock.
    let outer = refresh_now();
    let in_task: Rc<Cell<u64>> = Rc::default();
    let done = Countdown::new(1);
    {
        let (in_task, done) = (in_task.clone(), done.clone());
        let task = async move {
            sleep(Duration::from_millis(10)).await;
            in_task.set(now_ms());
            done.done();
        };
        assert!(spawn(task).is_ok());
    }
    block_on(done.wait());
    let after = now_ms();
    assert!(in_task.get() >= outer + 10, "CPU {me}: a task of a nested pass saw {}, the body {outer}", in_task.get());
    assert!(after >= in_task.get(), "CPU {me}: the cached time went back after the nested passes");
    assert!(after <= wall_ms(), "CPU {me}: the cached time {after} is ahead of the clock");
    after - outer
}

#[test_case]
fn now_ms_moves_forward_in_nested_passes() {
    cores();
    let mut ran = 0;
    for ap in 1..cores() {
        let moved = run_on(ap, now_ms_nested_here, 0).expect("run_on");
        assert!(moved >= 10, "CPU {ap}: the cached time moved {moved} ms over a 10 ms nested sleep");
        ran += 1;
    }
    assert!(ran >= 1);
}

// ---------------------------------------------------------------------------------------------------------------------
// Timers are judged by the pass's clock reading (taken at its top)

/// Shared by the two tasks of the "due during a pass" tests, both on one core.
#[derive(Default)]
struct DueShared {
    /// Passes of this core's loop, counted by the blocker (`next_turn`: it is polled once in each).
    pass: Cell<u64>,
    /// The current round (0: none yet) and its timer's deadline, ns of `time::now()`.
    round: Cell<u32>,
    deadline: Cell<u64>,
    /// How long before the deadline the blocker wakes by a timer of its own, in ns; 0: it is polled in every pass.
    lead: Cell<u64>,
    /// Set by the blocker when one poll of it began before the round's deadline and ended after it: the pass that
    /// poll was in, when it ended (ns) and this core's `halts` then.
    blocked: Cell<Option<(u64, u64, u64)>>,
    stop: Cell<bool>,
}

/// What the timer task of the "due during a pass" tests measured.
#[derive(Clone, Copy, Default)]
struct DueInPass {
    /// Rounds in which the deadline fell inside a poll of the blocker, of all rounds: polled in every pass, then
    /// woken by its own timer on an otherwise idle core.
    hits: [u32; 2],
    rounds: [u32; 2],
    /// Longest time from the end of the blocker's poll to the timer task's poll, ns.
    worst: u64,
}

/// How long the blocker's poll runs on past the deadline.
const DUE_OVERRUN_NS: u64 = 300_000;
/// Polled in every pass, the blocker starts its long poll in the first pass that begins this close to the deadline.
const DUE_WINDOW_NS: u64 = 200_000;
/// Hits wanted per mode, and the most rounds tried for them (a round misses when the vCPU was away over the window).
const DUE_HITS: u32 = 8;
const DUE_ROUNDS: u32 = 100;

/// Spins in one poll from before the round's deadline until `DUE_OVERRUN_NS` past it: the timer comes due during a
/// pass, after the pass read the clock (this poll began before the deadline, the pass before this poll).
async fn due_blocker(s: Rc<DueShared>, done: Rc<Countdown>) {
    let me = get_cpu_id();
    let mut seen = 0;
    loop {
        next_turn().await;
        s.pass.set(s.pass.get() + 1);
        if s.stop.get() {
            break;
        }
        if s.round.get() == seen {
            continue;
        }
        let deadline = s.deadline.get();
        let lead = s.lead.get();
        if lead != 0 {
            // Woken by a timer of its own shortly before the deadline: the core has nothing else to do, and sleeps.
            seen = s.round.get();
            sleep_until(time::Instant::from_nanos(deadline - lead)).await;
        }
        let now = ns_now();
        if now >= deadline {
            // Too late (the vCPU was away, or the wake took longer than the lead): the round does not count.
            seen = s.round.get();
            continue;
        }
        if lead == 0 && deadline - now > DUE_WINDOW_NS {
            continue;
        }
        seen = s.round.get();
        while ns_now() < deadline + DUE_OVERRUN_NS {
            core::hint::spin_loop();
        }
        s.blocked.set(Some((s.pass.get(), ns_now(), halts(me))));
        if lead != 0 {
            // No work of this task until well after the timer task must have run: only that timer keeps the core up.
            sleep_until(time::Instant::from_nanos(deadline + 4 * DUE_OVERRUN_NS)).await;
        }
    }
    done.done();
}

fn ns_now() -> u64 {
    time::now().as_nanos()
}

/// Sleeps until a deadline that the blocker's poll runs across, `DUE_HITS` times in each mode. The timer must fire
/// in the pass right after the one the blocker's poll was in (the next clock reading is past the deadline), never
/// early, and on an otherwise idle core without a `hlt` in between (nothing waits for the LAPIC to notice it).
async fn due_timer(s: Rc<DueShared>, out: Rc<Cell<DueInPass>>, done: Rc<Countdown>) {
    let me = get_cpu_id();
    let mut r = DueInPass::default();
    for (mode, idle) in [false, true].into_iter().enumerate() {
        let mut lead = if idle { 150_000 } else { 0 };
        while r.hits[mode] < DUE_HITS && r.rounds[mode] < DUE_ROUNDS {
            r.rounds[mode] += 1;
            s.blocked.set(None);
            let deadline = time::now() + Duration::from_millis(2) + Duration::from_nanos(lead);
            s.deadline.set(deadline.as_nanos());
            s.lead.set(lead);
            s.round.set(s.round.get() + 1);
            sleep_until(deadline).await;
            let woke = ns_now();
            let (pass, halted, cached) = (s.pass.get(), halts(me), now_ms());
            assert!(woke >= deadline.as_nanos(), "CPU {me}: a timer fired {} ns early", deadline.as_nanos() - woke);
            // The pass that fired it judged it by its own reading, which is also the cached time.
            assert!(cached >= wall_ms_at(deadline), "CPU {me}: a timer fired in a pass whose time is before it");
            let Some((blocked_pass, end, halts_then)) = s.blocked.get() else {
                // The blocker missed its window; on an idle core give its wake more room.
                if idle {
                    lead = (lead * 2).min(5_000_000);
                }
                continue;
            };
            r.hits[mode] += 1;
            r.worst = r.worst.max(woke.saturating_sub(end));
            if idle {
                assert_eq!(
                    halted, halts_then,
                    "CPU {me}: the core slept between the pass in which a timer came due and the timer's task"
                );
            } else {
                assert_eq!(
                    pass,
                    blocked_pass + 1,
                    "CPU {me}: a timer that came due during pass {blocked_pass} fired in pass {pass}, not the next"
                );
            }
        }
        assert_eq!(
            r.hits[mode], DUE_HITS,
            "CPU {me}: the deadline fell inside the blocker's poll in only {} of {} rounds (idle core: {idle})",
            r.hits[mode], r.rounds[mode]
        );
    }
    s.stop.set(true);
    out.set(r);
    done.done();
}

/// On the calling core, inside `block_on` (on an AP: nested in a call body).
fn due_during_a_pass_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let (s, out, done) = (Rc::new(DueShared::default()), Rc::<Cell<DueInPass>>::default(), Countdown::new(2));
    assert!(spawn(due_blocker(s.clone(), done.clone())).is_ok());
    assert!(spawn(due_timer(s, out.clone(), done.clone())).is_ok());
    block_on(done.wait());
    let r = out.get();
    assert_eq!(r.hits, [DUE_HITS; 2], "CPU {me}: the timer task did not finish");
    assert_eq!(timers_armed(), 0, "CPU {me}: timers left armed");
    r.worst
}

/// The timers of a pass are judged by the clock reading at its top (the same reading is the pass's cached time), so
/// one that comes due later in the pass waits for the next: it must fire there, on every core.
#[test_case]
fn a_timer_that_comes_due_during_a_pass_fires_in_the_next_pass_on_every_core() {
    let mut cores_done = 0;
    let mut worst = 0;
    run_on_all(due_during_a_pass_here, 0, |_, late| {
        cores_done += 1;
        worst = worst.max(late);
    })
    .expect("run_on_all failed");
    assert_eq!(cores_done, cores());
    info!("reactor: a timer due during a pass ran at most {worst} ns after that pass's long poll ended");
}

/// 0 while the tasks run on the AP, then the worst lateness in ns + 1.
static DUE_ON_AP: AtomicU64 = AtomicU64::new(0);

/// In a call body on the AP: spawns the blocker and returns the timer task (`spawn_on` spawns it), so both run in the
/// AP's own run loop (`run_ap`), not in a `block_on`.
fn due_tasks_for_the_run_loop(_: usize) -> impl Future<Output = ()> {
    let (s, out, done) = (Rc::new(DueShared::default()), Rc::<Cell<DueInPass>>::default(), Countdown::new(2));
    assert!(spawn(due_blocker(s.clone(), done.clone())).is_ok());
    async move {
        due_timer(s, out.clone(), done).await;
        assert_eq!(out.get().hits, [DUE_HITS; 2]);
        DUE_ON_AP.store(out.get().worst + 1, Ordering::Release);
    }
}

#[test_case]
fn a_timer_that_comes_due_during_a_pass_fires_in_the_next_pass_of_an_aps_run_loop() {
    let ap = cores() - 1;
    DUE_ON_AP.store(0, Ordering::Release);
    assert_eq!(spawn_on(ap, due_tasks_for_the_run_loop, 0), Ok(()));
    assert!(
        spin_until(Duration::from_secs(10), || DUE_ON_AP.load(Ordering::Acquire) != 0),
        "CPU {ap}'s tasks did not finish in 10 s"
    );
    let worst = DUE_ON_AP.load(Ordering::Acquire) - 1;
    info!("reactor: in CPU {ap}'s run loop a timer due during a pass ran {worst} ns after that pass's long poll ended");
    // The blocker ends in the pass after the timer task; then the AP is idle again.
    assert!(spin_until(Duration::from_secs(2), || is_sleeping(ap)), "CPU {ap} did not go back to sleep");
}

/// On the calling core: a clock reading from before the cached time (a TSC that stepped back) leaves the cached time
/// where it is; a later one moves it to exactly that reading's wall-clock time. Returns how far it was moved, in ms.
///
/// Isolation: the test leaves the cached time 2 ms ahead of the clock, then waits 3 ms, so no later test on this
/// core finds it ahead.
fn now_ms_refresh_here(_: usize) -> u64 {
    let me = get_cpu_id();
    let reactor = super::local().expect("no reactor on this core");
    let cached = refresh_now();
    assert!(cached != 0, "CPU {me}: the cached time is 0");
    let now = time::now();
    let second_ago = time::Instant::from_nanos(now.as_nanos().saturating_sub(1_000_000_000));
    assert!(wall_ms_at(second_ago) < cached, "CPU {me}: up for less than a millisecond");
    for earlier in [time::Instant::ZERO, second_ago] {
        assert_eq!(reactor.refresh(earlier), cached, "CPU {me}: an earlier clock reading moved the cached time back");
        assert_eq!(now_ms(), cached, "CPU {me}: the cached time went back");
    }
    let ahead = time::now() + Duration::from_millis(2);
    let moved = reactor.refresh(ahead);
    assert_eq!(moved, wall_ms_at(ahead), "CPU {me}: a later clock reading is not the cached time");
    assert!(moved > cached, "CPU {me}: 2 ms ahead is the same millisecond");
    assert_eq!(now_ms(), moved);
    // The real clock is behind it now: a refresh keeps it (or, 2 ms later, passes it).
    assert!(refresh_now() >= moved, "CPU {me}: a refresh moved the cached time back");
    time::busy_wait(Duration::from_millis(3));
    assert!(now_ms() <= wall_ms(), "CPU {me}: the cached time is still ahead of the clock");
    moved - cached
}

/// I2 of the design: on a core the cached time never goes back, even if the clock reading does.
#[test_case]
fn now_ms_never_goes_back_when_the_clock_reading_does() {
    let mut cores_done = 0;
    run_on_all(now_ms_refresh_here, 0, |cpu, moved| {
        assert!((1..=3).contains(&moved), "CPU {cpu}: a reading 2 ms ahead moved the cached time {moved} ms");
        cores_done += 1;
    })
    .expect("run_on_all failed");
    assert_eq!(cores_done, cores());
}
