//! Concurrency for `ci`, `check` and `qemu-test`: how many jobs may run at once, and an order-preserving parallel map.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use crate::Result;

/// Environment variable that caps the CPUs xtask plans for (default: `std::thread::available_parallelism`).
pub const JOBS_ENV: &str = "SIFRDB_JOBS";

/// vCPUs per test VM (`-smp 4`, see `qemu::qemu_args`).
pub const VM_CPUS: usize = 4;

/// The CPU budget: `SIFRDB_JOBS` if set, else the available parallelism (1 if unknown).
pub fn jobs() -> Result<usize> {
    let available = thread::available_parallelism().map_or(1, |n| n.get());
    parse_jobs(std::env::var(JOBS_ENV).ok().as_deref(), available)
}

fn parse_jobs(var: Option<&str>, available: usize) -> Result<usize> {
    match var.map(str::trim) {
        None | Some("") => Ok(available.max(1)),
        Some(value) => match value.parse::<usize>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(format!("{JOBS_ENV} must be a positive number, got `{value}`").into()),
        },
    }
}

/// How many test VMs may run at once with `jobs` CPUs, `reserved` of which other concurrent work (loom, miri) uses.
/// Each VM gets `VM_CPUS` host CPUs so the guest's timing tests (TSC/PM-timer/LAPIC calibrations, the TSC warp check)
/// are not starved; at least one VM always runs.
pub fn vm_slots(jobs: usize, reserved: usize) -> usize {
    (jobs.saturating_sub(reserved) / VM_CPUS).max(1)
}

/// Calls `f(index, item)` for every item, at most `workers` at once (each worker takes the next item in order, so
/// earlier items start first), and returns the results in item order whatever order they finished in. A panic in `f`
/// propagates once every worker has stopped.
pub fn parallel_map<T: Sync, R: Send>(items: &[T], workers: usize, f: impl Fn(usize, &T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    thread::scope(|s| {
        for _ in 0..workers.clamp(1, items.len().max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = f(i, item);
                    results.lock().unwrap_or_else(|p| p.into_inner())[i] = Some(result);
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|p| p.into_inner())
        .into_iter()
        .map(|r| r.expect("every item was processed (a worker panic would have propagated)"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn jobs_default_to_available_parallelism_and_can_be_overridden() {
        assert_eq!(parse_jobs(None, 24).unwrap(), 24);
        assert_eq!(parse_jobs(Some(""), 24).unwrap(), 24);
        assert_eq!(parse_jobs(None, 0).unwrap(), 1);
        assert_eq!(parse_jobs(Some(" 6 "), 24).unwrap(), 6);
        assert!(parse_jobs(Some("0"), 24).unwrap_err().to_string().contains("positive"));
        assert!(parse_jobs(Some("lots"), 24).unwrap_err().to_string().contains("SIFRDB_JOBS"));
    }

    #[test]
    fn vm_slots_give_each_vm_its_cpus_and_never_drop_to_zero() {
        assert_eq!(vm_slots(24, 0), 6);
        assert_eq!(vm_slots(24, 4), 5);
        assert_eq!(vm_slots(7, 0), 1);
        assert_eq!(vm_slots(2, 4), 1);
        assert_eq!(vm_slots(1, 0), 1);
    }

    #[test]
    fn results_keep_item_order_when_items_finish_out_of_order() {
        // Earlier items sleep longer, so they finish last.
        let items: Vec<u64> = (0..8).collect();
        let results = parallel_map(&items, 4, |i, &item| {
            thread::sleep(Duration::from_millis(40 - 5 * item));
            (i, item * 10)
        });
        assert_eq!(results, (0..8).map(|i| (i as usize, i * 10)).collect::<Vec<_>>());
    }

    #[test]
    fn never_runs_more_than_the_worker_limit_at_once() {
        for workers in [1, 3] {
            let running = AtomicUsize::new(0);
            let peak = AtomicUsize::new(0);
            let items = [(); 12];
            parallel_map(&items, workers, |_, _| {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(10));
                running.fetch_sub(1, Ordering::SeqCst);
            });
            assert_eq!(peak.load(Ordering::SeqCst), workers, "with {workers} workers");
        }
    }

    #[test]
    fn items_start_in_order() {
        let started = Mutex::new(Vec::new());
        let items: Vec<usize> = (0..10).collect();
        parallel_map(&items, 1, |i, _| started.lock().unwrap().push(i));
        assert_eq!(*started.lock().unwrap(), items);
    }

    #[test]
    fn empty_input_and_zero_workers_are_fine() {
        assert!(parallel_map(&[] as &[u8], 4, |_, _| 0).is_empty());
        assert_eq!(parallel_map(&[1, 2], 0, |_, &x| x * 2), [2, 4]);
    }
}
