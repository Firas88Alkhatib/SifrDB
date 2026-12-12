//! `sleep` and `timeout` on the per-core timer heap. A sleeping future registers its waker in this core's
//! `TimerHeap` (keyed by its deadline in nanoseconds of `time::now()`); the run loop wakes it once `now() >=
//! deadline` and arms the LAPIC one-shot for the earliest deadline when it sleeps. The future itself completes only
//! when it sees `now() >= deadline`, so it never completes early, whatever woke it.

use core::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use exec::TimerId;

use super::{bump, local};
use crate::time::{self, Duration, Instant};

/// A future that completes at (or after) its deadline. See [`sleep`].
#[must_use = "futures do nothing unless polled"]
pub struct Sleep {
    /// Nanoseconds of `time::now()`.
    deadline: u64,
    /// The timer while one is armed, and the core whose heap holds it.
    timer: Option<(TimerId, usize)>,
}

/// Completes `d` from now (not before). Poll it on one core (its timer lives in that core's heap).
pub fn sleep(d: Duration) -> Sleep {
    sleep_until(time::now() + d)
}

/// Completes at `deadline` of `time::now()` (not before).
pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep { deadline: deadline.as_nanos(), timer: None }
}

impl Sleep {
    /// The deadline.
    pub fn deadline(&self) -> Instant {
        Instant::from_nanos(self.deadline)
    }

    fn disarm(&mut self) {
        if let Some((id, core)) = self.timer.take()
            && let Some(reactor) = local()
        {
            debug_assert_eq!(core, reactor.me, "a sleep dropped or completed on another core than its timer's");
            reactor.timers.with(|t| t.cancel(id));
        }
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if time::now().as_nanos() >= self.deadline {
            self.disarm();
            return Poll::Ready(());
        }
        let Some(reactor) = local() else {
            // No reactor (before `init`): nothing would wake it, so poll again.
            cx.waker().wake_by_ref();
            return Poll::Pending;
        };
        let (deadline, armed) = (
            self.deadline,
            self.timer.map(|(id, core)| {
                debug_assert_eq!(core, reactor.me, "a sleep polled on another core than its timer's");
                id
            }),
        );
        let timer = reactor.timers.with(|timers| {
            if let Some(id) = armed
                && let Some(waker) = timers.payload_mut(id)
            {
                if !waker.will_wake(cx.waker()) {
                    waker.clone_from(cx.waker());
                }
                return Some(id);
            }
            timers.insert(deadline, cx.waker().clone()).ok()
        });
        if timer.is_none() {
            // Every timer of this core is armed: poll again in the next pass (correct, but busy).
            bump(&reactor.stats().timer_overflows, 1);
            cx.waker().wake_by_ref();
        }
        self.timer = timer.map(|id| (id, reactor.me));
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// [`timeout`]'s error: the deadline passed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elapsed;

/// A future that resolves to its inner future's output, or to `Err(Elapsed)` if a deadline passes first. See
/// [`timeout`].
#[must_use = "futures do nothing unless polled"]
pub struct Timeout<F> {
    future: F,
    sleep: Sleep,
}

/// Runs `future` for at most `d`: `Ok(output)` if it completes first, `Err(Elapsed)` once `d` has passed (then
/// `future` is dropped with the `Timeout`, e.g. a [`Request`](super::Request) frees its entry).
pub fn timeout<F: Future>(d: Duration, future: F) -> Timeout<F> {
    Timeout { future, sleep: sleep(d) }
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `future` is structurally pinned: it is never moved out of `self` (no method hands it out by value
        // and `Timeout` has no `Drop` that could move it). `sleep` is `Unpin` and not pinned.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: as above; `this.future` stays where it is for as long as `self` is pinned.
        if let Poll::Ready(output) = unsafe { Pin::new_unchecked(&mut this.future) }.poll(cx) {
            return Poll::Ready(Ok(output));
        }
        Pin::new(&mut this.sleep).poll(cx).map(|()| Err(Elapsed))
    }
}
