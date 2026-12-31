//! MGET's parts (roadmap 8.1c). A core answers for the keys it owns with one block ([`kvstore::gather`]): small values
//! copied, large ones lent, one release for all of it, whatever the number of keys (`Outcome::Many`).
//!
//! No holds and no order between the cores: a part is atomic on its core, and the whole may straddle a multi-key write
//! (ADR 0012). A part whose keys are all in memory runs at once. Else it is a job (`jobs`) that holds its keys in the
//! core's sequencer while a reader (`lsm`) reads the missing ones, one after another ([`read`]), so a value read stays
//! current while later ones are read. The values read stay with the reader until every key is known, then the part
//! lends or copies them. It writes nothing and takes no room, so it never parks once it runs. A key that a frozen
//! store had at first, and whose flush ended meanwhile, is read in another round: the known keys only grow.
//!
//! A value read stays current except by time: the copy the reader keeps carries the table's expiry, and the part
//! judges it when it is built (ADR 0013: a command judges expiry when it executes). A value that has already expired
//! when it is read is absent for good, and is not copied at all.
//!
//! # Memory
//!
//! Values lent from the memtables cost nothing new (as GET). Values read from tables and the parts' blocks do: a core
//! holds at most [`GATHER_CAP`] bytes of them (heap footprint). A value is charged before it is copied, a block once it
//! is made (its size is not known before; under 1 MiB, and it goes at once if it does not fit); the charge ([`Charge`])
//! is given back when the part is released (its block remembers it), so a slow client keeps it until its reply is
//! written. A part that would go past the budget, also one made only from memory, answers `-OOM` ([`Fail::GatherOom`])
//! and gives everything back: waiting for room with keys and memory held could deadlock.

#[cfg(test)]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use kvstore::{
    Value,
    exec::{KeyList, TableState},
    gather::{GatherError, Mentions, Reads, gather},
    heap_cost,
    value::expired,
};

use super::{Args, Fail, JobRun, KeyRef, Outcome, OwnedKeys, Step, jobs, with_request, with_store};
use crate::{
    cpu::{get_cpu_id, smp::call::MAX_CPUS},
    reactor,
};

/// Bytes that one core's parts may hold in blocks and in values read from tables (module docs): seven of the largest
/// values (8 MiB each on the heap) and their blocks.
pub const GATHER_CAP: usize = 64 << 20;
/// A multi-key job's reads let the rest of the core run after this many keys or bytes ([`Pace`]).
const YIELD_KEYS: usize = 64;
const YIELD_BYTES: usize = 256 << 10;

/// The pauses of a multi-key job between its keys (MGET's part, and `lsm`'s other jobs), also when every block is
/// cached and no read would wait.
pub(super) struct Pace {
    keys: usize,
    bytes: usize,
}

impl Pace {
    pub(super) fn new() -> Pace {
        Pace { keys: 0, bytes: 0 }
    }

    /// Before each key: a pause once enough keys or bytes went by. Not `yield_once`: this core's network and mesh must
    /// get their turn too.
    pub(super) async fn key(&mut self) {
        self.keys += 1;
        if self.keys >= YIELD_KEYS || self.bytes >= YIELD_BYTES {
            *self = Pace::new();
            reactor::next_turn().await;
            #[cfg(test)]
            pace_hold().await;
        }
    }

    /// A value of `bytes` was read.
    pub(super) fn read(&mut self, bytes: usize) {
        self.bytes += bytes;
    }
}

/// Test hooks: a multi-key job's pauses ([`Pace`]) last while `PACE_HOLD` is set; the jobs in one now.
#[cfg(test)]
pub(crate) static PACE_HOLD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
#[cfg(test)]
pub(crate) static PACE_HELD: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];

#[cfg(test)]
async fn pace_hold() {
    let me = get_cpu_id();
    if PACE_HOLD[me].load(Ordering::Relaxed) {
        PACE_HELD[me].fetch_add(1, Ordering::Relaxed);
        while PACE_HOLD[me].load(Ordering::Relaxed) {
            reactor::next_turn().await;
        }
        PACE_HELD[me].fetch_sub(1, Ordering::Relaxed);
    }
}

/// One core's budget: written by that core only.
#[repr(align(128))]
struct Budget {
    used: AtomicUsize,
    refused: AtomicU64,
}

static BUDGETS: [Budget; MAX_CPUS] =
    [const { Budget { used: AtomicUsize::new(0), refused: AtomicU64::new(0) } }; MAX_CPUS];

/// Test hook: a core's budget instead of [`GATHER_CAP`].
#[cfg(test)]
pub(crate) static CAP: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(GATHER_CAP) }; MAX_CPUS];

fn cap() -> usize {
    #[cfg(test)]
    return CAP[get_cpu_id()].load(Ordering::Relaxed);
    #[cfg(not(test))]
    GATHER_CAP
}

/// Bytes charged on core `cpu` now.
pub fn charged(cpu: usize) -> usize {
    BUDGETS.get(cpu).map_or(0, |b| b.used.load(Ordering::Relaxed))
}

/// Parts of core `cpu` refused over its budget.
pub fn refused(cpu: usize) -> u64 {
    BUDGETS.get(cpu).map_or(0, |b| b.refused.load(Ordering::Relaxed))
}

/// Takes `bytes` off this core's charge (a part was released, or never made).
pub(super) fn give_back(bytes: usize) {
    if bytes != 0 {
        let b = &BUDGETS[get_cpu_id()];
        let used = b.used.load(Ordering::Relaxed);
        debug_assert!(used >= bytes, "kv: an MGET part gives back more than was charged");
        b.used.store(used.saturating_sub(bytes), Ordering::Relaxed);
    }
}

/// What a part being made was charged so far; given back on drop unless the part took it over.
struct Charge(usize);

impl Charge {
    fn add(&mut self, bytes: usize) -> Result<(), Fail> {
        let b = &BUDGETS[get_cpu_id()];
        let used = b.used.load(Ordering::Relaxed);
        if bytes > cap().saturating_sub(used) {
            b.refused.store(b.refused.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
            return Err(Fail::GatherOom);
        }
        b.used.store(used + bytes, Ordering::Relaxed);
        self.0 += bytes;
        Ok(())
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        give_back(self.0);
    }
}

/// Runs an MGET's part on this core with the values read so far (`charge`: what they were charged, the part's from
/// now on if it is made). A value that expired between its read and now is nil in the part, but its charge goes into
/// the part's with the others and is given back only when the part is released (its memory is freed earlier, when
/// the reader's `reads` are dropped): the charge is an upper bound for that while.
fn run(args: &Args<'_>, reads: &Reads, charge: &mut Charge) -> Step {
    let Args::Keys { keys, cores } = *args else { return Step::Done(Outcome::Err(Fail::Internal)) };
    let owned = OwnedKeys { keys, values: &[], cores, me: get_cpu_id() };
    match with_store(|m| gather(m, &owned, reads, charge.0, reactor::now_ms())) {
        Some(Ok(part)) => {
            if let Err(f) = charge.add(part.block_cost()) {
                return Step::Done(Outcome::Err(f));
            }
            debug_assert_eq!(charge.0, part.charge(), "kv: an MGET part remembers another charge");
            charge.0 = 0;
            let p = part.into_raw();
            Step::Done(Outcome::Many { ptr: p.items, n: p.n, raw: p.raw, core: get_cpu_id() })
        }
        Some(Err(GatherError::Read(_))) => Step::Read,
        Some(Err(GatherError::Oom)) => Step::Done(Outcome::Err(Fail::Oom)),
        None => Step::Done(Outcome::Err(Fail::Internal)),
    }
}

/// An MGET's part with nothing read from the tables yet.
pub(super) fn first_run(args: &Args<'_>) -> Step {
    run(args, &Reads::new(), &mut Charge(0))
}

/// Reads the keys of job `id` (an MGET's part: `keys`, those of `cores` owners that are this core's) that no memtable
/// has, and answers it. `state` looks one key up in the tables and hands its state to the closure it is given.
pub(super) async fn read(
    id: u16,
    keys: &[KeyRef],
    cores: usize,
    mut state: impl AsyncFnMut(&[u8], &mut dyn FnMut(TableState<'_>)) -> Result<(), Fail>,
) {
    let owned = OwnedKeys { keys, values: &[], cores, me: get_cpu_id() };
    let (mut reads, mut charge) = (Reads::new(), Charge(0));
    let Ok(mentions) = Mentions::new(&owned) else { return jobs::complete(id, Outcome::Err(Fail::Oom)) };
    let mut pace = Pace::new();
    loop {
        for i in 0..keys.len() {
            let Some((hash, key)) = owned.key(i) else { continue };
            if reads.has(i) {
                continue;
            }
            pace.key().await;
            if !with_store(|m| super::lsm::memtables_miss(m, hash, key)).unwrap_or(false) {
                continue;
            }
            match mentions.share(&owned, &mut reads, i) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => return jobs::complete(id, Outcome::Err(Fail::Oom)),
            }
            let mut value = Ok(None);
            let found = state(key, &mut |s| match s {
                TableState::Value { data: v, expiry } => {
                    pace.read(v.len());
                    // A value that has expired by now (this core's cached time, ADR 0013) is absent for good: not
                    // copied and not charged, so no `-OOM` for a value that will be nil.
                    if expired(expiry, reactor::now_ms()) {
                        return;
                    }
                    // Charged first: refused before any memory is taken. The copy keeps the expiry: the part is
                    // built later (more reads, pauses), and `gather` judges the value again then.
                    value = charge.add(heap_cost(Value::footprint_of(v.len()))).and_then(|()| {
                        let mut copy = Value::try_from_slice(v).map_err(|_| Fail::Oom)?;
                        copy.set_expiry(expiry);
                        Ok(Some(copy))
                    });
                }
                TableState::Absent | TableState::Deleted => {}
            })
            .await;
            let stored = match (found, value) {
                (Err(f), _) | (_, Err(f)) => Err(f),
                (_, Ok(v)) => reads.insert(i, v).map_err(|_| Fail::Oom),
            };
            if let Err(f) = stored {
                return jobs::complete(id, Outcome::Err(f));
            }
        }
        let Some(m) = jobs::job_msg(id) else { return };
        let step = with_request(&m, |_, args| run(&args, &reads, &mut charge));
        match super::finish_job(id, step.unwrap_or(Step::Done(Outcome::Err(Fail::Internal)))) {
            JobRun::Done => return,
            // A flush took a key out of memory since it was looked up: read it too.
            JobRun::Read => {}
            JobRun::Busy => return jobs::retry(id),
        }
    }
}
