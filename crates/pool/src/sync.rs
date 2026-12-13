//! The atomics the shared part ([`Shared`](crate::Shared)) uses: `core`'s normally, loom's under `cfg(loom)` so the
//! loom models explore their interleavings. The owner-only part ([`Local`](crate::Local)) uses plain fields.

#[cfg(loom)]
pub use loom::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

#[cfg(not(loom))]
pub use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
