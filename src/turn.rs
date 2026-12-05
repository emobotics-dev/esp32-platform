// SPDX-License-Identifier: MIT OR Apache-2.0
//! Turns at one resource, first come first served, for a fixed set of users.
//!
//! A mutex hands itself to whoever asks first once it is free, and a task that
//! releases it and asks again in the same poll is first: a TLS handshake took
//! a crypto worker back for each of its operations while the task it had woken
//! still waited, and an ISO 15118 charge-loop record waited out the whole
//! handshake, past the vehicle's timeout. Here the turn goes to the user that
//! has waited longest.
//!
//! [`Turns::lanes`] hands out exactly `N` [`Lane`]s, once, and nothing else
//! makes one. A lane waits with at most one request, so at most `N` wait, and
//! the queue, which holds `N`, cannot overflow.

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::{
    blocking_mutex::raw::CriticalSectionRawMutex,
    mutex::{Mutex, MutexGuard},
    semaphore::{FairSemaphore, Semaphore as _, SemaphoreReleaser},
};

/// One resource, taken in turns by `N` lanes.
pub struct Turns<const N: usize> {
    queue: FairSemaphore<CriticalSectionRawMutex, N>,
    handed_out: AtomicBool,
}

impl<const N: usize> Turns<N> {
    #[must_use]
    pub const fn new() -> Self {
        Self { queue: FairSemaphore::new(1), handed_out: AtomicBool::new(false) }
    }

    /// The `N` lanes, the first time; `None` after.
    pub fn lanes(&'static self) -> Option<[Lane<N>; N]> {
        if self.handed_out.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(core::array::from_fn(|_| Lane { turns: self, one: Mutex::new(()) }))
    }
}

impl<const N: usize> Default for Turns<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// One user's way to a turn.
pub struct Lane<const N: usize> {
    turns: &'static Turns<N>,
    /// This lane's one place in the queue, whatever its user overlaps.
    one: Mutex<CriticalSectionRawMutex, ()>,
}

impl<const N: usize> Lane<N> {
    /// Wait for this lane's turn, behind every lane that asked before it.
    ///
    /// # Panics
    /// Never: a lane queues one request, so at most `N` wait in a queue of `N`.
    pub async fn turn(&self) -> Turn<'_, N> {
        let one = self.one.lock().await;
        let held = match self.turns.queue.acquire(1).await {
            Ok(held) => held,
            // At most one request per lane waits, and there are N lanes.
            Err(full) => panic!("turn: more waiting than lanes: {full:?}"),
        };
        Turn { _held: held, _one: one }
    }
}

/// The resource is this lane's until the turn is dropped.
pub struct Turn<'a, const N: usize> {
    _held: SemaphoreReleaser<'static, FairSemaphore<CriticalSectionRawMutex, N>>,
    _one: MutexGuard<'a, CriticalSectionRawMutex, ()>,
}

#[cfg(test)]
mod tests {
    use core::{
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use super::*;

    fn poll<F: core::future::Future>(f: core::pin::Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    /// A user that releases and asks again at once waits behind one that
    /// asked while it held the turn.
    #[test]
    fn the_turn_goes_to_who_waited_longest() {
        static TURNS: Turns<2> = Turns::new();
        let [a, b] = TURNS.lanes().unwrap();
        let first = pin!(a.turn());
        let Poll::Ready(held) = poll(first) else { panic!("a free resource is taken at once") };
        let mut waiting = pin!(b.turn());
        assert!(poll(waiting.as_mut()).is_pending());
        drop(held);
        let mut again = pin!(a.turn());
        assert!(poll(again.as_mut()).is_pending(), "a must not barge past b");
        let Poll::Ready(b_held) = poll(waiting) else { panic!("b waited longest") };
        assert!(poll(again.as_mut()).is_pending());
        drop(b_held);
        assert!(poll(again).is_ready());
    }

    #[test]
    fn the_lanes_are_handed_out_once() {
        static TURNS: Turns<3> = Turns::new();
        assert!(TURNS.lanes().is_some());
        assert!(TURNS.lanes().is_none());
    }

    /// Two requests from one lane: the second waits for the first's turn to
    /// end without taking a place of its own, so the queue cannot fill.
    #[test]
    fn one_lane_queues_one_request() {
        static TURNS: Turns<1> = Turns::new();
        let [a] = TURNS.lanes().unwrap();
        let Poll::Ready(held) = poll(pin!(a.turn())) else { panic!("free") };
        let mut second = pin!(a.turn());
        let mut third = pin!(a.turn());
        assert!(poll(second.as_mut()).is_pending());
        assert!(poll(third.as_mut()).is_pending(), "a full queue would have panicked here");
        drop(held);
        assert!(poll(second).is_ready());
    }
}
