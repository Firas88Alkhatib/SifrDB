//! Cross-core calls (roadmap 1.3): run `fn(usize) -> u64` on another core and get the result back. Small on purpose:
//! for bring-up and tests; the real cross-core message rings come in roadmap 2.1–2.2.
//!
//! There is one [`Slot`] per (target, caller) pair, N×N in all, each two cache lines: the request line is written only
//! by the caller core, the response line only by the target core, so no line has two writers and no CAS or lock is
//! needed. A call posts the function and argument, then a new sequence number (release), sends one fixed IPI
//! (`CALL_VECTOR`) and spins until the target publishes that sequence number as done (acquire), or times out. A caller
//! uses its slot for one call at a time: a nested call from the same core to the same target while the outer one is
//! pending fails with [`CallError::Busy`].
//!
//! An AP that finished per-core init runs [`serve`]: with interrupts off it scans its slots, and if nothing is pending
//! it sleeps with `sti; hlt` (STI's one-instruction interrupt shadow means an IPI that arrives after the scan still
//! wakes the `hlt`, so a wakeup is never lost). Once `reactor::init` has built every core's reactor, `serve` hands the
//! AP to the reactor's run loop, which serves the slots the same way ([`serve_pending_here`], [`pending_here`] in its
//! sleep re-check). The IPI handler only counts and EOIs; calls run in the idle loop with interrupts enabled, so they
//! may take exceptions and interrupts (their own LAPIC timer, say). A serving AP that is
//! itself waiting for a call keeps serving its own slots meanwhile, so two APs calling each other (or A → B → A) do
//! not deadlock.
//!
//! The BSP does not serve calls (it runs `init`, then the kernel's main flow): `run_on(0, ..)` from an AP fails with
//! [`CallError::Offline`], and `run_on_all` from an AP skips the BSP.

use alloc::boxed::Box;
use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use spin::Once;
use x86_64::instructions::interrupts;

use crate::{
    cpu::{CPU_MAP, get_cpu_id, idt::CALL_VECTOR, per_cpu::with_local_apic},
    time::{self, Duration},
};

/// How long `run_on` / `run_on_all` wait for a target before giving up on it.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on cores for `run_on_all`'s on-stack sequence array.
pub const MAX_CPUS: usize = 256;

/// Written only by the caller core of this slot; read by the target.
#[repr(C, align(64))]
struct Request {
    /// Sequence number of the latest posted call; pending while it differs from `Response::started`.
    seq: AtomicU64,
    /// A `fn(usize) -> u64`.
    func: AtomicUsize,
    arg: AtomicUsize,
    /// A call through this slot is in flight (only the caller core reads or writes it).
    busy: AtomicBool,
    /// A call timed out: the target may still run it later and read `func`/`arg`, so the slot is never reused.
    poisoned: AtomicBool,
}

/// Written only by the target core of this slot.
#[repr(C, align(64))]
struct Response {
    /// Sequence number of the last call the target started (so a nested scan does not run it again).
    started: AtomicU64,
    /// Sequence number of the last completed call.
    done: AtomicU64,
    result: AtomicU64,
}

/// One (target, caller) pair: a request line and a response line.
#[repr(C)]
pub struct Slot {
    request: Request,
    response: Response,
}

const _: () = assert!(size_of::<Slot>() == 128 && align_of::<Slot>() == 64);

/// Per-core serving state, written only by that core; on its own line, away from the response lines callers poll.
#[repr(C, align(64))]
struct Core {
    /// Set once the core runs `serve`.
    online: AtomicBool,
}

impl Slot {
    const fn new() -> Slot {
        Slot {
            request: Request {
                seq: AtomicU64::new(0),
                func: AtomicUsize::new(0),
                arg: AtomicUsize::new(0),
                busy: AtomicBool::new(false),
                poisoned: AtomicBool::new(false),
            },
            response: Response { started: AtomicU64::new(0), done: AtomicU64::new(0), result: AtomicU64::new(0) },
        }
    }

    /// Marks the slot in use by its caller core (only that core touches `busy`, so plain loads and stores suffice).
    fn take(&self, target: usize) -> Result<(), CallError> {
        if self.request.poisoned.load(Ordering::Relaxed) {
            return Err(CallError::Poisoned(target));
        }
        if self.request.busy.load(Ordering::Relaxed) {
            return Err(CallError::Busy(target));
        }
        self.request.busy.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn finish(&self, completed: bool) {
        if !completed {
            self.request.poisoned.store(true, Ordering::Relaxed);
        }
        self.request.busy.store(false, Ordering::Relaxed);
    }

    /// Posts `f(arg)`; returns its sequence number. The previous call through this slot (if any) is done, so the
    /// target no longer reads `func`/`arg`.
    fn post(&self, f: fn(usize) -> u64, arg: usize) -> u64 {
        let seq = self.request.seq.load(Ordering::Relaxed) + 1;
        self.request.func.store(f as usize, Ordering::Relaxed);
        self.request.arg.store(arg, Ordering::Relaxed);
        // Release: the target's acquire load of `seq` makes `func` and `arg` visible.
        self.request.seq.store(seq, Ordering::Release);
        seq
    }

    /// Whether the target has a call in this slot it has not started yet. Target core only.
    fn pending(&self) -> bool {
        self.request.seq.load(Ordering::Acquire) != self.response.started.load(Ordering::Relaxed)
    }

    /// Runs the pending call, if any. Target core only, interrupts enabled.
    fn run_pending(&self) -> bool {
        // Acquire: pairs with `post`'s release, so `func` and `arg` below are the ones for `seq`.
        let seq = self.request.seq.load(Ordering::Acquire);
        if seq == self.response.started.load(Ordering::Relaxed) {
            return false;
        }
        self.response.started.store(seq, Ordering::Relaxed);
        let func = self.request.func.load(Ordering::Relaxed);
        let arg = self.request.arg.load(Ordering::Relaxed);
        // SAFETY: `post` stored `func` from a `fn(usize) -> u64` before releasing `seq`, which was acquired above;
        // fn pointers and `usize` have the same size, and the value round-trips unchanged.
        let f = unsafe { core::mem::transmute::<usize, fn(usize) -> u64>(func) };
        let result = f(arg);
        self.response.result.store(result, Ordering::Relaxed);
        // Release: the caller's acquire of `done` sees `result`, and this core no longer reads `func`/`arg`.
        self.response.done.store(seq, Ordering::Release);
        true
    }
}

/// Why a cross-core call failed. Each variant names the target CPU index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The slots do not exist yet (before `smp::init` started the APs).
    NotReady,
    /// No such CPU in the CPU map.
    NoSuchCpu(usize),
    /// The core does not serve calls: the BSP, or an AP that did not finish per-core init.
    Offline(usize),
    /// This core already has a call to that core in flight (a nested call to the same target).
    Busy(usize),
    /// The core did not finish the call within `CALL_TIMEOUT`; this core's slot to it is now poisoned.
    Timeout(usize),
    /// An earlier call from this core to that core timed out, so the slot can't be reused safely.
    Poisoned(usize),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            CallError::NotReady => f.write_str("cross-core calls are not set up yet"),
            CallError::NoSuchCpu(cpu) => write!(f, "CPU {cpu} does not exist"),
            CallError::Offline(cpu) => write!(f, "CPU {cpu} does not serve calls"),
            CallError::Busy(cpu) => write!(f, "a call to CPU {cpu} from this core is already in flight"),
            CallError::Timeout(cpu) => write!(f, "CPU {cpu} did not answer within {CALL_TIMEOUT:?}"),
            CallError::Poisoned(cpu) => write!(f, "CPU {cpu} timed out on an earlier call from this core"),
        }
    }
}

struct Calls {
    cpus: usize,
    /// `slots[target * cpus + caller]`.
    slots: Box<[Slot]>,
    cores: Box<[Core]>,
}

impl Calls {
    fn slot(&self, target: usize, caller: usize) -> &Slot {
        &self.slots[target * self.cpus + caller]
    }

    /// The slots `cpu` serves, one per caller.
    fn served_by(&self, cpu: usize) -> &[Slot] {
        &self.slots[cpu * self.cpus..(cpu + 1) * self.cpus]
    }

    /// Runs every pending call to `me` (one pass); whether any ran. `me` must be the calling core, serving.
    fn serve_pending(&self, me: usize) -> bool {
        let mut ran = false;
        for slot in self.served_by(me) {
            ran |= slot.run_pending();
        }
        ran
    }

    /// Spins until call `seq` in `slot` is done or `timeout_ticks` after `start`. A serving caller (`me` online) keeps
    /// running calls to itself meanwhile, so mutual and nested calls between APs complete; except inside a mesh `poll`
    /// callback, where calls to this core wait until `poll` returns.
    fn wait(&self, slot: &Slot, seq: u64, me: usize, start: u64, timeout_ticks: u64) -> Option<u64> {
        // A wait inside a reactor pass (a task or handler calling `run_on`): ring the doorbells the pass owes now, and
        // let the calls served meanwhile check theirs at once (they may wait for the cores they send to).
        let _unbatched = crate::reactor::unbatched();
        // Inside a mesh `poll` callback this core must not run calls: one could `poll` again (mesh module docs). They
        // stay pending and run once `poll` has returned.
        let serving = self.cores[me].online.load(Ordering::Relaxed) && !crate::mesh::polling_here();
        // Calls served here run with the caller's interrupt flag; `serve` runs calls with interrupts on, and a call
        // that turned them off must not wait on another core (nested calls would run without interrupts).
        debug_assert!(!serving || interrupts::are_enabled(), "a serving core waits on a call with interrupts off");
        // Acquire: pairs with the target's release of `done`, so `result` is the one for `seq`.
        while slot.response.done.load(Ordering::Acquire) != seq {
            if time::tsc::read().wrapping_sub(start) > timeout_ticks {
                return None;
            }
            if !(serving && self.serve_pending(me)) {
                core::hint::spin_loop();
            }
        }
        Some(slot.response.result.load(Ordering::Relaxed))
    }
}

static CALLS: Once<Calls> = Once::new();

/// Allocates the N×N slots for `cpus` cores. Called by `smp::init` before any AP starts.
pub(super) fn init(cpus: usize) -> Result<(), &'static str> {
    if cpus > MAX_CPUS {
        return Err("more cores than smp::call::MAX_CPUS");
    }
    CALLS.call_once(|| Calls {
        cpus,
        slots: (0..cpus * cpus).map(|_| Slot::new()).collect(),
        cores: (0..cpus).map(|_| Core { online: AtomicBool::new(false) }).collect(),
    });
    Ok(())
}

/// Marks the calling AP as serving calls. `ap_entry` calls it after per-core init and before it reports `Ready`, so
/// every core `smp::init` saw ready accepts calls. A call posted before `serve` first scans is not lost: its IPI stays
/// pending in the IRR until the `sti; hlt` there (or the scan finds it first).
pub(super) fn set_online() -> Result<(), &'static str> {
    let calls = CALLS.get().ok_or("cross-core call slots not allocated")?;
    let core = calls.cores.get(get_cpu_id()).ok_or("CPU index out of range")?;
    // Release: a caller that sees `online` (acquire) sees this core's per-core init.
    core.online.store(true, Ordering::Release);
    Ok(())
}

/// Whether core `cpu` serves calls.
pub(crate) fn is_online(cpu: usize) -> bool {
    CALLS.get().and_then(|c| c.cores.get(cpu)).is_some_and(|c| c.online.load(Ordering::Acquire))
}

/// Sends the wakeup IPI to each CPU index in `cpus` (one `with_local_apic` for all of them).
fn wake(cpus: impl Iterator<Item = usize>) {
    let Some(map) = CPU_MAP.get() else { return };
    // SAFETY: only cores that finished `per_cpu_init` run code that can reach here: the BSP after it (the slots,
    // checked by the callers, are created later) and APs only inside `serve`. The closure does not re-enter
    // `with_local_apic`. The targets are APs in `serve`, which handle `CALL_VECTOR` with an EOI.
    unsafe {
        with_local_apic(|lapic| {
            for cpu in cpus {
                lapic.send_ipi(map[cpu].apic_id, CALL_VECTOR);
            }
        });
    }
}

/// Runs `f(arg)` on core `cpu` and returns its result, waiting up to `CALL_TIMEOUT`. On the calling core itself it
/// just calls `f`. Not from an interrupt handler (it spins for the answer).
pub fn run_on(cpu: usize, f: fn(usize) -> u64, arg: usize) -> Result<u64, CallError> {
    run_on_with_timeout(cpu, f, arg, CALL_TIMEOUT)
}

/// `run_on` with its own timeout. After a timeout this core's slot to `cpu` is poisoned for good.
pub(crate) fn run_on_with_timeout(
    cpu: usize,
    f: fn(usize) -> u64,
    arg: usize,
    timeout: Duration,
) -> Result<u64, CallError> {
    let me = get_cpu_id();
    if cpu == me {
        return Ok(f(arg));
    }
    let calls = CALLS.get().ok_or(CallError::NotReady)?;
    if cpu >= calls.cpus {
        return Err(CallError::NoSuchCpu(cpu));
    }
    if !calls.cores[cpu].online.load(Ordering::Acquire) {
        return Err(CallError::Offline(cpu));
    }
    let slot = calls.slot(cpu, me);
    slot.take(cpu)?;
    let seq = slot.post(f, arg);
    let start = time::tsc::read();
    wake(core::iter::once(cpu));
    let result = calls.wait(slot, seq, me, start, time::nanos_to_tsc(timeout));
    slot.finish(result.is_some());
    result.ok_or(CallError::Timeout(cpu))
}

/// Runs `f(arg)` on every core at the same time (the calling core included, inline), then hands each result to
/// `each(cpu, result)` in CPU order. From an AP the BSP is skipped (it never serves calls). Fails without running
/// anything if another core is offline or already has a call from this core in flight; on a timeout it still waits
/// for the others, then returns the first error.
pub fn run_on_all(f: fn(usize) -> u64, arg: usize, mut each: impl FnMut(usize, u64)) -> Result<(), CallError> {
    let me = get_cpu_id();
    // `init` guarantees `calls.cpus <= MAX_CPUS` (the size of `seqs` below).
    let calls = CALLS.get().ok_or(CallError::NotReady)?;
    let targets = || (0..calls.cpus).filter(move |&cpu| cpu != me && cpu != 0);
    let bsp = (me != 0).then_some(0);
    // Check every target first, so a failure here has taken no slot.
    if let Some(cpu) = targets().find(|&cpu| !calls.cores[cpu].online.load(Ordering::Acquire)) {
        return Err(CallError::Offline(cpu));
    }
    for cpu in targets() {
        if let Err(e) = calls.slot(cpu, me).take(cpu) {
            // Give back the slots taken so far.
            targets().take_while(|&c| c != cpu).for_each(|c| calls.slot(c, me).finish(true));
            return Err(e);
        }
    }
    let mut seqs = [0u64; MAX_CPUS];
    for cpu in targets() {
        seqs[cpu] = calls.slot(cpu, me).post(f, arg);
    }
    let start = time::tsc::read();
    wake(targets());

    let local = f(arg);
    let timeout = time::nanos_to_tsc(CALL_TIMEOUT);
    let mut first_error = None;
    for (cpu, &seq) in seqs.iter().enumerate().take(calls.cpus) {
        if cpu == me {
            each(cpu, local);
            continue;
        }
        if Some(cpu) == bsp {
            continue;
        }
        let slot = calls.slot(cpu, me);
        let result = calls.wait(slot, seq, me, start, timeout);
        slot.finish(result.is_some());
        match result {
            Some(result) => each(cpu, result),
            None => {
                first_error.get_or_insert(CallError::Timeout(cpu));
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Runs every call pending for this core (one pass); whether any ran. For the reactor's run loop: this core must
/// serve calls (an AP after `set_online`), interrupts enabled.
pub(crate) fn serve_pending_here() -> bool {
    CALLS.get().is_some_and(|calls| calls.serve_pending(get_cpu_id()))
}

/// Whether a call to this core is waiting (the reactor's re-check before it sleeps).
pub(crate) fn pending_here() -> bool {
    CALLS.get().is_some_and(|calls| calls.served_by(get_cpu_id()).iter().any(Slot::pending))
}

/// The idle loop of an AP after per-core init: serves its slots, sleeping in `hlt` between calls, until this core's
/// reactor is ready; then runs the reactor's loop instead (which serves the slots too). Interrupts must be set up on
/// this core (`per_cpu_init`).
pub(super) fn serve() -> ! {
    let me = get_cpu_id();
    let Some(calls) = CALLS.get() else {
        // `smp::init` creates the slots before starting any AP, so this does not happen; without them the core just
        // sleeps, and calls to it fail as not ready.
        crate::cpu::halt_loop()
    };
    // `ap_entry` already marked this core online (`set_online`) before it reported `Ready`.
    loop {
        // `reactor::init` kicks every AP with a call once the reactors are ready, so a sleeping AP gets here.
        if crate::reactor::ready_here() {
            crate::reactor::run_ap();
        }
        interrupts::disable();
        if !calls.served_by(me).iter().any(Slot::pending) {
            // `sti; hlt`: an IPI that arrives after the scan above is taken in `hlt`, not lost.
            interrupts::enable_and_hlt();
            continue;
        }
        interrupts::enable();
        calls.serve_pending(me);
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use super::{CallError, run_on, run_on_all, run_on_with_timeout};
    use crate::cpu::{CPU_MAP, get_cpu_id, per_cpu::get_cpu_info};
    use crate::reactor::halts;
    use crate::time::Duration;

    fn cpu_count() -> usize {
        let n = CPU_MAP.get().expect("CPU map not initialized").len();
        // xtask runs QEMU with -smp 4: at least one AP, so these tests are not vacuous.
        assert!(n >= 2, "no APs");
        n
    }

    fn this_cpu(arg: usize) -> u64 {
        ((get_cpu_id() as u64) << 32) | arg as u64
    }

    fn call_ipis(_: usize) -> u64 {
        // SAFETY: called through `run_on`, so this core finished `per_cpu_init`.
        unsafe { get_cpu_info() }.call_ipis.load(Ordering::Relaxed)
    }

    #[test_case]
    fn run_on_returns_the_result_from_the_target_core() {
        for cpu in 0..cpu_count() {
            assert_eq!(run_on(cpu, this_cpu, 7), Ok(((cpu as u64) << 32) | 7), "call to CPU {cpu}");
        }
    }

    /// Round trips to each AP through the wakeup IPI, with the AP asleep in `hlt` before each call (in the reactor's
    /// run loop, which serves the calls and sleeps after `reactor::IDLE_POLL` without work: each round waits for its
    /// sleep announcement).
    ///
    /// A round counts as "halted" when the AP's halt counter moved during the call (the AP counts a halt after `hlt`
    /// returns and before it serves the call). The AP announces its sleep before its re-check, so a call posted in
    /// that window is found by the re-check and served without a `hlt`: legitimate, and frequent when the host
    /// deschedules the vCPU between the announcement and the `hlt` (a loaded host: "halted only 65 times in 300
    /// calls" was seen under `cargo xtask ci`). Such rounds are not counted, and the test keeps calling until
    /// `HALTED` rounds were seen, at most `MAX_ROUNDS` calls (a 10% halt rate is enough; an idle host halts in nearly
    /// every round). Non-vacuous: an AP that never halts, or a wakeup that does not end its `hlt` (the call times
    /// out), fails it.
    #[test_case]
    fn many_round_trips_use_the_wakeup_ipi_and_the_ap_halts_between_calls() {
        const HALTED: u64 = 100;
        const MAX_ROUNDS: usize = 1000;
        for cpu in 1..cpu_count() {
            let ipis_before = run_on(cpu, call_ipis, 0).expect("call failed");
            let (mut rounds, mut halted) = (0usize, 0u64);
            while halted < HALTED {
                assert!(rounds < MAX_ROUNDS, "CPU {cpu}: halted in only {halted} of {rounds} calls");
                let asleep = || crate::reactor::is_sleeping(cpu);
                let deadline = crate::time::now() + Duration::from_secs(1);
                while !asleep() {
                    assert!(crate::time::now() < deadline, "CPU {cpu} never went to sleep");
                    core::hint::spin_loop();
                }
                let before = halts(cpu);
                assert_eq!(run_on(cpu, this_cpu, rounds), Ok(((cpu as u64) << 32) | rounds as u64));
                halted += u64::from(halts(cpu) != before);
                rounds += 1;
            }
            let ipis = run_on(cpu, call_ipis, 0).expect("call failed") - ipis_before;
            // Every call sends one IPI; the last one may still be in flight, and two could coalesce in the IRR.
            assert!(ipis >= rounds as u64 / 2, "CPU {cpu}: only {ipis} wakeup IPIs for {rounds} calls");
            crate::s_println!("CPU {cpu}: {halted} halts in {rounds} calls, {ipis} wakeup IPIs");
        }
    }

    #[test_case]
    fn run_on_all_runs_on_every_core_concurrently() {
        let n = cpu_count();
        let mut seen = [false; super::MAX_CPUS];
        run_on_all(this_cpu, 3, |cpu, result| {
            assert_eq!(result, ((cpu as u64) << 32) | 3, "result from CPU {cpu}");
            seen[cpu] = true;
        })
        .expect("run_on_all failed");
        assert!(seen[..n].iter().all(|&s| s));
    }

    /// An AP calling another AP works (the caller is a serving core, not the BSP), and the BSP does not serve calls.
    #[test_case]
    fn an_ap_can_call_another_ap_but_not_the_bsp() {
        fn call_next(_: usize) -> u64 {
            let n = CPU_MAP.get().expect("CPU map").len();
            let next = get_cpu_id() % (n - 1) + 1;
            assert_eq!(run_on(0, this_cpu, 0), Err(CallError::Offline(0)));
            run_on(next, this_cpu, 9).expect("AP to AP call failed")
        }
        let n = cpu_count();
        let next = 1 % (n - 1) + 1;
        assert_eq!(run_on(1, call_next, 0), Ok(((next as u64) << 32) | 9));
    }

    #[test_case]
    fn invalid_targets_are_rejected() {
        let n = cpu_count();
        assert_eq!(run_on(n, this_cpu, 0), Err(CallError::NoSuchCpu(n)));
        // The caller itself runs inline, no mailbox needed.
        assert_eq!(run_on(0, this_cpu, 1), Ok(1));
    }

    /// Two APs call each other at the same time (each while running a call from the BSP): both complete, because a
    /// waiting serving core keeps serving its own slots.
    #[test_case]
    fn two_aps_calling_each_other_at_once_both_complete() {
        static MET: crate::cpu::smp::barrier::SpinBarrier = crate::cpu::smp::barrier::SpinBarrier::new();
        fn call_partner(_: usize) -> u64 {
            let me = get_cpu_id();
            if me != 1 && me != 2 {
                return 0;
            }
            let partner = 3 - me;
            // Both are inside a call from the BSP before either calls the other.
            assert!(MET.wait(2, crate::time::Duration::from_secs(2)), "CPU {me}: partner never arrived");
            run_on(partner, this_cpu, me).expect("mutual call failed")
        }
        if cpu_count() < 3 {
            return;
        }
        let mut results = [0u64; super::MAX_CPUS];
        run_on_all(call_partner, 0, |cpu, r| results[cpu] = r).expect("run_on_all failed");
        assert_eq!(results[1], (2 << 32) | 1, "CPU 1's call to CPU 2");
        assert_eq!(results[2], (1 << 32) | 2, "CPU 2's call to CPU 1");
    }

    /// A → B → A: the inner call back to A runs on A while A waits for B.
    #[test_case]
    fn nested_call_back_to_the_caller_completes() {
        fn back_to_one(_: usize) -> u64 {
            run_on(1, this_cpu, 5).expect("call back to CPU 1 failed")
        }
        fn via_two(_: usize) -> u64 {
            run_on(2, back_to_one, 0).expect("call to CPU 2 failed")
        }
        if cpu_count() < 3 {
            return;
        }
        assert_eq!(run_on(1, via_two, 0), Ok((1 << 32) | 5));
    }

    /// From an AP, `run_on_all` covers every core but the BSP (which does not serve calls).
    #[test_case]
    fn run_on_all_from_an_ap_skips_the_bsp() {
        fn all_from_here(_: usize) -> u64 {
            let mut mask = 0u64;
            run_on_all(this_cpu, 0, |cpu, r| {
                assert_eq!(r >> 32, cpu as u64);
                mask |= 1 << cpu;
            })
            .expect("run_on_all from an AP failed");
            mask
        }
        let n = cpu_count().min(64);
        let all_aps = (((1u128 << n) - 1) as u64) & !1;
        assert_eq!(run_on(1, all_from_here, 0), Ok(all_aps));
    }

    /// A nested call from the same core to the same target while the outer one is in flight is refused.
    #[test_case]
    fn nested_call_to_the_same_target_is_busy() {
        fn inner(_: usize) -> u64 {
            // On CPU 2, called by CPU 1: CPU 1's slot to 2 is in use, but 2 → 1 is a different slot.
            run_on(1, again_from_one, 0).expect("call back failed")
        }
        fn again_from_one(_: usize) -> u64 {
            // On CPU 1 while its call to CPU 2 is in flight.
            match run_on(2, this_cpu, 0) {
                Err(CallError::Busy(2)) => 1,
                other => panic!("expected Busy(2), got {other:?}"),
            }
        }
        fn outer(_: usize) -> u64 {
            run_on(2, inner, 0).expect("call to CPU 2 failed")
        }
        if cpu_count() < 3 {
            return;
        }
        assert_eq!(run_on(1, outer, 0), Ok(1));
    }

    #[test_case]
    fn every_ready_ap_serves_calls() {
        for cpu in 1..cpu_count() {
            assert!(super::is_online(cpu), "CPU {cpu} reported ready but does not serve calls");
        }
        assert!(!super::is_online(0), "the BSP does not serve calls");
    }

    /// A call that outlives its timeout: the caller gets `Timeout`, its slot to that core is poisoned (the next call
    /// through it is refused), and the late call still runs to completion on the target, which keeps serving.
    /// Uses the pair (target 2, caller 3) and poisons it for the rest of this test binary: no other test calls CPU 2
    /// from CPU 3.
    #[test_case]
    fn a_timed_out_call_poisons_its_slot_and_still_completes_late() {
        static RELEASE: AtomicBool = AtomicBool::new(false);
        static LATE_RUNS: AtomicU64 = AtomicU64::new(0);
        fn stuck(_: usize) -> u64 {
            while !RELEASE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            LATE_RUNS.fetch_add(1, Ordering::Release);
            7
        }
        fn time_out_from_three(_: usize) -> u64 {
            assert_eq!(run_on_with_timeout(2, stuck, 0, Duration::from_millis(1)), Err(CallError::Timeout(2)));
            assert_eq!(run_on(2, this_cpu, 0), Err(CallError::Poisoned(2)));
            // Other slots of this core are unaffected.
            assert_eq!(run_on(1, this_cpu, 0), Ok(1 << 32));
            1
        }
        if cpu_count() < 4 {
            return;
        }
        assert_eq!(run_on(3, time_out_from_three, 0), Ok(1));
        assert_eq!(LATE_RUNS.load(Ordering::Acquire), 0, "the stuck call finished before it was released");
        RELEASE.store(true, Ordering::Release);
        let deadline = crate::time::now() + Duration::from_secs(2);
        while LATE_RUNS.load(Ordering::Acquire) == 0 {
            assert!(crate::time::now() < deadline, "the late call never completed");
            core::hint::spin_loop();
        }
        assert_eq!(run_on(2, this_cpu, 4), Ok((2 << 32) | 4), "CPU 2 stopped serving after the late call");
    }

    /// `run_on_all` that fails part-way through taking slots gives the taken ones back. On CPU 1, inside its pending
    /// call to CPU 3 (1 → 3 → 1), `run_on_all` takes the slot to CPU 2, finds the slot to CPU 3 busy and returns
    /// `Busy(3)`; CPU 1 can still call CPU 2 afterwards.
    #[test_case]
    fn run_on_all_gives_back_slots_when_a_later_one_is_busy() {
        fn on_one_nested(_: usize) -> u64 {
            let mut ran = false;
            assert_eq!(run_on_all(this_cpu, 0, |_, _| ran = true), Err(CallError::Busy(3)));
            assert!(!ran, "run_on_all ran something although it failed");
            run_on(2, this_cpu, 1).expect("the slot from CPU 1 to CPU 2 was not given back")
        }
        fn on_three(_: usize) -> u64 {
            run_on(1, on_one_nested, 0).expect("call back to CPU 1 failed")
        }
        fn on_one(_: usize) -> u64 {
            run_on(3, on_three, 0).expect("call to CPU 3 failed")
        }
        if cpu_count() < 4 {
            return;
        }
        assert_eq!(run_on(1, on_one, 0), Ok((2 << 32) | 1));
    }

    /// Memory allocated on one core and freed on another goes through the heap's remote-free path, both ways.
    #[test_case]
    fn heap_memory_can_be_freed_on_another_core() {
        static PATTERN: AtomicU64 = AtomicU64::new(0);
        fn alloc_box(arg: usize) -> u64 {
            Box::into_raw(Box::new([arg as u64; 8])) as u64
        }
        fn free_box(ptr: usize) -> u64 {
            // SAFETY: `ptr` came from `Box::into_raw` of a `[u64; 8]` (on another core) and is freed only here.
            let b = unsafe { Box::from_raw(ptr as *mut [u64; 8]) };
            PATTERN.store(b[7], Ordering::Relaxed);
            b[0]
        }
        for cpu in 1..cpu_count() {
            for round in 0..64usize {
                let ptr = run_on(cpu, alloc_box, round).expect("alloc on AP failed");
                assert_eq!(free_box(ptr as usize), round as u64);
                let ptr = alloc_box(round + 1000) as usize;
                assert_eq!(run_on(cpu, free_box, ptr), Ok(round as u64 + 1000));
                assert_eq!(PATTERN.load(Ordering::Relaxed), round as u64 + 1000);
            }
        }
        // The heap still works on every core afterwards.
        run_on_all(alloc_box, 1, |cpu, ptr| {
            let _ = cpu;
            free_box(ptr as usize);
        })
        .expect("run_on_all failed");
    }
}
