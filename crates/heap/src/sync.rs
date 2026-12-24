//! The atomics the remote-free stack ([`RemoteStack`](crate::remote::RemoteStack)) uses: `core`'s normally, loom's
//! under `cfg(loom)` so the loom models explore their interleavings. Everything else in the crate is owner-only and
//! uses plain fields.

#[cfg(loom)]
pub use loom::sync::atomic::{AtomicPtr, Ordering};

#[cfg(not(loom))]
pub use core::sync::atomic::{AtomicPtr, Ordering};
