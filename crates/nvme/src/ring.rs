//! Queue bookkeeping (NVMe Base 2.0, 3.3.1 "Memory-Based Transport Queue Model"): the driver's view of a submission
//! queue's tail and head and of a completion queue's head and phase tag. No memory access: the driver writes entries
//! at the slots these return and reads the completion entry at [`CqRing::head`].
//!
//! - A queue of `n` entries is **empty** when head = tail and **full** when head = (tail + 1) mod n (3.3.1.5): it
//!   holds at most `n − 1` commands.
//! - The completion queue starts zeroed with expected phase 1; the controller writes each entry with the current
//!   phase, which inverts every time it wraps to slot 0 (3.3.1.2, 4.2.4 "Phase Tag"). The driver's expected phase
//!   inverts at the same point, so an entry is new exactly when its phase tag equals the expected one.
//! - The submission queue's head is learned from each completion's SQ Head Pointer (4.2.2): it may only move forward
//!   over entries the driver submitted (between the old head and the tail). A slot is free once the controller has
//!   fetched its entry, not once the command completed: the caller bounds the commands in flight (by command
//!   identifier) to at most the completion queue's size − 1, so the controller never finds the completion queue full.

/// Why a queue operation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingError {
    /// The submission queue holds `size − 1` commands: wait for completions.
    Full,
    /// A completion reported an SQ head outside the submitted range (a device bug).
    BadSqHead { head: u16, reported: u16, tail: u16 },
}

/// Tail and head of a submission queue of `size` entries (2..=65536).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqRing {
    size: u32,
    tail: u32,
    head: u32,
}

impl SqRing {
    /// An empty queue of `size` entries, or `None` outside 2..=65536.
    pub const fn new(size: u32) -> Option<SqRing> {
        if size < 2 || size > 1 << 16 {
            return None;
        }
        Some(SqRing { size, tail: 0, head: 0 })
    }

    pub const fn size(&self) -> u32 {
        self.size
    }

    /// The tail doorbell value: the slot the next command goes to.
    pub const fn tail(&self) -> u16 {
        self.tail as u16
    }

    pub const fn head(&self) -> u16 {
        self.head as u16
    }

    /// Commands submitted and not yet consumed by the controller (per the last SQ head it reported).
    pub const fn outstanding(&self) -> u32 {
        (self.tail + self.size - self.head) % self.size
    }

    pub const fn is_full(&self) -> bool {
        (self.tail + 1) % self.size == self.head
    }

    pub const fn is_empty(&self) -> bool {
        self.tail == self.head
    }

    /// Takes the tail slot for a command (the caller writes the entry there, then rings the doorbell with
    /// [`tail`](Self::tail)). `Full` when `size − 1` are outstanding.
    pub fn push(&mut self) -> Result<u16, RingError> {
        if self.is_full() {
            return Err(RingError::Full);
        }
        let slot = self.tail;
        self.tail = (self.tail + 1) % self.size;
        Ok(slot as u16)
    }

    /// Records the SQ head a completion reported. It must lie in `head..=tail` (circularly): the controller cannot
    /// consume entries it was not given, nor move the head backwards.
    pub fn set_head(&mut self, reported: u16) -> Result<(), RingError> {
        let reported = u32::from(reported);
        let ahead = (reported + self.size - self.head) % self.size;
        if reported >= self.size || ahead > self.outstanding() {
            return Err(RingError::BadSqHead { head: self.head as u16, reported: reported as u16, tail: self.tail() });
        }
        self.head = reported;
        Ok(())
    }
}

/// Head and expected phase tag of a completion queue of `size` entries (2..=65536).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CqRing {
    size: u32,
    head: u32,
    phase: bool,
}

impl CqRing {
    /// A zeroed queue of `size` entries (expected phase 1), or `None` outside 2..=65536.
    pub const fn new(size: u32) -> Option<CqRing> {
        if size < 2 || size > 1 << 16 {
            return None;
        }
        Some(CqRing { size, head: 0, phase: true })
    }

    pub const fn size(&self) -> u32 {
        self.size
    }

    /// The slot of the next completion to look at (and, after [`advance`](Self::advance), the head doorbell value).
    pub const fn head(&self) -> u16 {
        self.head as u16
    }

    /// The phase tag a new entry at [`head`](Self::head) carries.
    pub const fn phase(&self) -> bool {
        self.phase
    }

    /// Whether the entry at `head` whose DW3 is `dw3` was posted since the driver last consumed this slot.
    pub const fn is_new(&self, dw3: u32) -> bool {
        crate::cqe::phase_of(dw3) == self.phase
    }

    /// Consumes the entry at `head`; returns the new head (the doorbell value). Inverts the expected phase on wrap.
    pub fn advance(&mut self) -> u16 {
        self.head += 1;
        if self.head == self.size {
            self.head = 0;
            self.phase = !self.phase;
        }
        self.head as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert!(SqRing::new(0).is_none() && SqRing::new(1).is_none() && SqRing::new(65537).is_none());
        assert!(CqRing::new(1).is_none() && CqRing::new(65537).is_none());
        assert_eq!(SqRing::new(65536).unwrap().size(), 65536);
        assert_eq!(CqRing::new(2).unwrap().size(), 2);
    }

    #[test]
    fn sq_full_and_empty() {
        let mut sq = SqRing::new(4).unwrap();
        assert!(sq.is_empty());
        assert_eq!([sq.push(), sq.push(), sq.push()], [Ok(0), Ok(1), Ok(2)]);
        assert!(sq.is_full());
        assert_eq!(sq.push(), Err(RingError::Full), "a queue of n holds n - 1");
        assert_eq!(sq.tail(), 3);
        sq.set_head(2).unwrap();
        assert_eq!(sq.outstanding(), 1);
        assert_eq!(sq.push(), Ok(3));
        assert_eq!(sq.push(), Ok(0), "wraps");
        assert_eq!(sq.tail(), 1);
        sq.set_head(1).unwrap();
        assert!(sq.is_empty());
    }

    #[test]
    fn sq_head_must_stay_in_the_submitted_range() {
        let mut sq = SqRing::new(8).unwrap();
        sq.push().unwrap();
        sq.push().unwrap();
        sq.set_head(1).unwrap();
        // Backwards, past the tail, outside the queue.
        for bad in [0, 3, 7, 8, u16::MAX] {
            assert_eq!(
                sq.set_head(bad),
                Err(RingError::BadSqHead { head: 1, reported: bad, tail: 2 }),
                "reported {bad}"
            );
        }
        sq.set_head(1).unwrap();
        sq.set_head(2).unwrap();
        assert!(sq.is_empty());
    }

    #[test]
    fn cq_phase_inverts_on_wrap() {
        let mut cq = CqRing::new(3).unwrap();
        let p1 = 1 << 16;
        assert!(cq.is_new(p1) && !cq.is_new(0), "a zeroed entry is old");
        assert_eq!([cq.advance(), cq.advance()], [1, 2]);
        assert!(cq.phase());
        assert_eq!(cq.advance(), 0);
        assert!(!cq.phase());
        assert!(cq.is_new(0) && !cq.is_new(p1), "second pass: phase 0 is new");
    }
}
