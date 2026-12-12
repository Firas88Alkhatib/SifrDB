//! The atomics the shared parts ([`Inbox`](crate::Inbox), [`SleepFlag`](crate::SleepFlag)) use: `core`'s normally,
//! loom's under `cfg(loom)` so the loom models explore their interleavings. Owner-only state uses `Cell`s, which loom
//! does not need to see (one thread touches them).

#[cfg(loom)]
pub(crate) use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(not(loom))]
pub(crate) use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A sequentially consistent fence (a full barrier: no later load is performed before an earlier store is visible).
///
/// On x86-64 hardware builds this is a locked no-op RMW on the top of the stack (`lock or qword ptr [rsp], 0`), which
/// orders like `mfence` for ordinary write-back memory but is cheaper on current cores (Linux uses the same idiom for
/// `smp_mb`). Under loom and miri (and on other targets) it is `fence(SeqCst)`, so the models check the real fence.
#[inline(always)]
pub(crate) fn full_fence() {
    #[cfg(all(target_arch = "x86_64", not(loom), not(miri)))]
    // SAFETY: a locked OR of 0 into the 8 bytes at RSP: they belong to the current stack (the caller's frame or the
    // return address), and OR-ing 0 leaves them unchanged; a locked instruction is atomic, so an interrupt can't see a
    // torn value. No `nomem`: the asm is also a compiler barrier for every memory access around it.
    unsafe {
        core::arch::asm!("lock or qword ptr [rsp], 0", options(nostack));
    }
    #[cfg(not(all(target_arch = "x86_64", not(loom), not(miri))))]
    {
        #[cfg(loom)]
        loom::sync::atomic::fence(Ordering::SeqCst);
        #[cfg(not(loom))]
        core::sync::atomic::fence(Ordering::SeqCst);
    }
}
