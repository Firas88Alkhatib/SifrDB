//! Compile-time limits, checked as doctests only (`cfg(doctest)`: never part of a build). Each `compile_fail` case has
//! a passing twin with the same harness at the limit, so a failure for an unrelated reason (a typo) would show up
//! there. The twins are `no_run`: the limits are post-monomorphization constants, so building them is the check, and
//! running the 4096-task executor and 65534-timer heap under miri would take minutes.
//!
//! The task table must hold 1..=`MAX_TASKS` tasks (the checks are post-monomorphization constants, so the executor
//! must be instantiated):
//!
//! ```no_run
//! # struct Rt;
//! # impl exec::Runtime for Rt {
//! #     fn current_core() -> usize { 0 }
//! #     fn wake_local(_: usize, _: u64) {}
//! #     fn wake_remote(_: usize, _: usize, _: u64) {}
//! # }
//! let one = Box::pin(exec::Executor::<Rt, 1, 64>::new(0));
//! assert_eq!(one.capacity(), 1);
//! let mut place = Box::<exec::Executor<Rt, { exec::MAX_TASKS }, 64>>::new_uninit();
//! exec::Executor::init_in_place(&mut place, 0);
//! ```
//!
//! ```compile_fail
//! # struct Rt;
//! # impl exec::Runtime for Rt {
//! #     fn current_core() -> usize { 0 }
//! #     fn wake_local(_: usize, _: u64) {}
//! #     fn wake_remote(_: usize, _: usize, _: u64) {}
//! # }
//! let none = Box::pin(exec::Executor::<Rt, 0, 64>::new(0));
//! ```
//!
//! ```compile_fail
//! # struct Rt;
//! # impl exec::Runtime for Rt {
//! #     fn current_core() -> usize { 0 }
//! #     fn wake_local(_: usize, _: u64) {}
//! #     fn wake_remote(_: usize, _: usize, _: u64) {}
//! # }
//! let mut place = Box::<exec::Executor<Rt, { exec::MAX_TASKS + 1 }, 64>>::new_uninit();
//! exec::Executor::init_in_place(&mut place, 0);
//! ```
//!
//! An inbox holds at most `MAX_TASKS` tasks:
//!
//! ```no_run
//! let inbox = Box::new(exec::Inbox::<{ exec::MAX_TASKS }>::new());
//! assert!(inbox.is_empty());
//! ```
//!
//! ```compile_fail
//! let inbox = Box::new(exec::Inbox::<{ exec::MAX_TASKS + 1 }>::new());
//! ```
//!
//! A timer heap holds 1..65535 timers:
//!
//! ```no_run
//! let one = exec::TimerHeap::<u8, 1>::new();
//! let mut most = Box::<exec::TimerHeap<u8, 65534>>::new_uninit();
//! exec::TimerHeap::init_in_place(&mut most);
//! // SAFETY: `init_in_place` initialized it.
//! let most = unsafe { most.assume_init() };
//! assert_eq!((one.capacity(), most.capacity()), (1, 65534));
//! ```
//!
//! ```compile_fail
//! let none = exec::TimerHeap::<u8, 0>::new();
//! ```
//!
//! ```compile_fail
//! let mut too_many = Box::<exec::TimerHeap<u8, 65535>>::new_uninit();
//! exec::TimerHeap::init_in_place(&mut too_many);
//! ```
