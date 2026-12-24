// SPDX-License-Identifier: MIT OR Apache-2.0
//! The compose queue's bookkeeping: which slot runs, which are free, what is done.
//!
//! The counters run free and wrap, so every comparison is of a difference.

use super::QUEUE_DEPTH;

/// Completion token of a queued op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fence(u32);

/// Ops submitted and retired since boot. Not atomic: the caller holds the lock
/// the interrupt takes, so deciding to start the engine cannot miss its EOF.
pub(super) struct Ring {
    submitted: u32,
    retired: u32,
}

impl Ring {
    pub(super) const fn new() -> Self {
        Self { submitted: 0, retired: 0 }
    }

    const fn in_flight(&self) -> u32 {
        self.submitted.wrapping_sub(self.retired)
    }

    pub(super) const fn is_idle(&self) -> bool {
        self.in_flight() == 0
    }

    pub(super) const fn retired(&self) -> u32 {
        self.retired
    }

    const fn slot(index: u32) -> usize {
        // `QUEUE_DEPTH` divides 2^32, so slots stay in order across the wrap.
        index as usize % QUEUE_DEPTH
    }

    /// The slot of the `nth` op from here, if that many are free.
    pub(super) fn free_slot(&self, nth: usize) -> Option<usize> {
        let used = self.in_flight() as usize;
        let index = u32::try_from(nth).ok()?;
        (used.checked_add(nth)? < QUEUE_DEPTH).then(|| Self::slot(self.submitted.wrapping_add(index)))
    }

    /// Queue the op written to the next free slot. Returns its fence, and the
    /// slot to start if the engine was idle.
    pub(super) fn submit(&mut self) -> (Fence, Option<usize>) {
        let start = self.is_idle().then(|| Self::slot(self.submitted));
        let fence = Fence(self.submitted);
        self.submitted = self.submitted.wrapping_add(1);
        (fence, start)
    }

    /// Retire the running op, and return the slot to start next. An EOF with
    /// nothing in flight is a late one of an aborted op, and retires nothing.
    pub(super) fn retire(&mut self) -> Option<usize> {
        if self.is_idle() {
            return None;
        }
        self.retired = self.retired.wrapping_add(1);
        (!self.is_idle()).then(|| Self::slot(self.retired))
    }

    /// Give up everything in flight.
    pub(super) fn abort(&mut self) {
        self.retired = self.submitted;
    }

    /// Whether the op behind `fence` has been retired.
    pub(super) const fn is_complete(&self, fence: Fence) -> bool {
        self.submitted.wrapping_sub(fence.0) > self.in_flight()
    }

    /// The fence of the last op submitted, while anything is in flight.
    pub(super) fn last(&self) -> Option<Fence> {
        (!self.is_idle()).then(|| Fence(self.submitted.wrapping_sub(1)))
    }
}

const _: () = assert!(QUEUE_DEPTH.is_power_of_two(), "a slot index wraps with its counter");

#[cfg(test)]
mod tests {
    use super::{QUEUE_DEPTH, Ring};

    #[test]
    fn an_idle_engine_is_started_and_a_busy_one_is_not() {
        let mut ring = Ring::new();
        let (a, start) = ring.submit();
        assert_eq!(start, Some(0));
        let (b, start) = ring.submit();
        assert_eq!(start, None, "the interrupt starts it");
        assert!(!ring.is_complete(a) && !ring.is_complete(b));

        assert_eq!(ring.retire(), Some(1));
        assert!(ring.is_complete(a) && !ring.is_complete(b));
        assert_eq!(ring.retire(), None);
        assert!(ring.is_complete(b) && ring.is_idle());
    }

    #[test]
    fn an_op_queued_as_the_last_one_finishes_is_started() {
        let mut ring = Ring::new();
        ring.submit();
        let slot = ring.free_slot(0);
        // The EOF between writing the slot and queueing it.
        assert_eq!(ring.retire(), None);
        assert_eq!(ring.submit().1, slot);
    }

    #[test]
    fn a_full_ring_has_no_free_slot() {
        let mut ring = Ring::new();
        assert!(ring.free_slot(QUEUE_DEPTH - 1).is_some());
        assert!(ring.free_slot(QUEUE_DEPTH).is_none());
        for _ in 0..QUEUE_DEPTH {
            ring.submit();
        }
        assert!(ring.free_slot(0).is_none());
        ring.retire();
        assert_eq!(ring.free_slot(0), Some(0));
        assert!(ring.free_slot(1).is_none());
    }

    #[test]
    fn a_late_eof_after_an_abort_retires_nothing() {
        let mut ring = Ring::new();
        let (lost, _) = ring.submit();
        ring.abort();
        assert!(ring.is_complete(lost));
        assert_eq!(ring.retire(), None);
        assert_eq!(ring.retired(), 1);
        assert!(ring.submit().1.is_some(), "the next op starts");
    }

    #[test]
    fn the_counters_wrap_in_order() {
        let mut ring = Ring { submitted: u32::MAX, retired: u32::MAX };
        let (before, start) = ring.submit();
        assert_eq!(start, Some(QUEUE_DEPTH - 1));
        let (after, _) = ring.submit();
        assert_eq!(ring.last(), Some(after));
        assert_eq!(ring.retire(), Some(0));
        assert!(ring.is_complete(before) && !ring.is_complete(after));
        ring.retire();
        assert!(ring.is_complete(before) && ring.is_complete(after));
        assert_eq!(ring.last(), None);
    }
}
