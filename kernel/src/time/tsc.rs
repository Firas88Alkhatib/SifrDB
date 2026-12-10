//! Reading the time-stamp counter.

use core::arch::asm;

/// The TSC, ordered after every earlier instruction: `lfence; rdtsc`.
///
/// RDTSC alone is not serializing, so the CPU may execute it before earlier instructions finish (or, as seen from a
/// timed region, read the counter "too early"). LFENCE waits until all earlier instructions have completed locally
/// (Intel SDM Vol. 2B, RDTSC; AMD APM Vol. 3, RDTSC, which needs LFENCE to be dispatch-serializing: always the case on
/// Zen, and what Linux's `rdtsc_ordered` relies on). Later instructions can still start before RDTSC; RDTSCP or a
/// trailing LFENCE would stop that, but no caller here needs it. The asm is not `nomem`, so it is also a compiler
/// barrier: the compiler can't move memory accesses across the read.
#[inline(always)]
pub fn read() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: LFENCE and RDTSC only read the TSC into EDX:EAX; RDTSC is allowed in ring 0 whatever CR4.TSD says. No
    // memory or flags are touched.
    unsafe { asm!("lfence", "rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags)) };
    (u64::from(hi) << 32) | u64::from(lo)
}
