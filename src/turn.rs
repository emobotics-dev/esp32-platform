// SPDX-License-Identifier: MIT OR Apache-2.0
//! Turns at one resource for a fixed set of users, round robin, on atomics.
//!
//! A mutex goes to whoever asks first once it is free, and a task that
//! releases it and asks again in the same poll is first: a TLS handshake took
//! a crypto worker back for each of its operations while the task it had woken
//! still waited, and an ISO 15118 charge-loop record waited out the whole
//! handshake, past the vehicle's timeout. Here a turn that ends goes to the
//! next waiting lane after it, so a lane waits for at most `N - 1` turns.
//!
//! [`Turns::lanes`] hands out exactly `N` [`Lane`]s, once. A lane asks for one
//! turn at a time; asking again before that turn has ended is a bug in its
//! user and panics.

use core::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
    task::{Context, Poll},
};

use atomic_waker::AtomicWaker;

const IDLE: u8 = 0;
const WAITING: u8 = 1;
/// The ending turn was handed to this lane; it holds it once it polls.
const GRANTED: u8 = 2;
const HOLDING: u8 = 3;

/// One resource, taken in turns by `N` lanes. Owned by whatever owns the
/// resource, and lent to the lanes.
pub struct Turns<const N: usize> {
    /// No lane holds or has been granted the resource.
    free: AtomicBool,
    lanes: [AtomicU8; N],
    wakers: [AtomicWaker; N],
    handed_out: AtomicBool,
}

impl<const N: usize> Turns<N> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            free: AtomicBool::new(true),
            lanes: [const { AtomicU8::new(IDLE) }; N],
            wakers: [const { AtomicWaker::new() }; N],
            handed_out: AtomicBool::new(false),
        }
    }

    /// The `N` lanes, the first time; `None` after.
    pub fn lanes(&self) -> Option<[Lane<'_, N>; N]> {
        if self.handed_out.swap(true, SeqCst) {
            return None;
        }
        Some(core::array::from_fn(|me| Lane { turns: self, me }))
    }

    /// Hand the turn `from` holds to the next waiting lane, or free it.
    fn pass_on(&self, from: usize) {
        loop {
            if self.grant_next(from) {
                return;
            }
            self.free.store(true, SeqCst);
            // A lane that began waiting after the scan saw the resource taken.
            // Either it claims `free` now, or the scan below finds it.
            if !self.lanes.iter().any(|l| l.load(SeqCst) == WAITING) {
                return;
            }
            if self.free.compare_exchange(true, false, SeqCst, SeqCst).is_err() {
                return;
            }
        }
    }

    /// Grant the turn to the first waiting lane after `from`.
    fn grant_next(&self, from: usize) -> bool {
        // `from` itself comes last and is never waiting: it holds the turn.
        (0..N).cycle().skip(from.saturating_add(1)).take(N).any(|next| {
            let granted = self.lanes[next].compare_exchange(WAITING, GRANTED, SeqCst, SeqCst).is_ok();
            if granted {
                self.wakers[next].wake();
            }
            granted
        })
    }
}

impl<const N: usize> Default for Turns<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// One user's way to a turn.
pub struct Lane<'a, const N: usize> {
    turns: &'a Turns<N>,
    me: usize,
}

impl<'a, const N: usize> Lane<'a, N> {
    /// Wait for this lane's turn.
    ///
    /// # Panics
    /// If this lane is already waiting for or holding a turn: one at a time.
    #[must_use = "a future does nothing unless awaited"]
    pub fn turn(&self) -> Waiting<'a, N> {
        Waiting { turns: self.turns, me: self.me, asked: false }
    }
}

/// A lane waiting for its turn. Dropped while waiting, it withdraws, and a
/// turn already handed to it passes on.
pub struct Waiting<'a, const N: usize> {
    turns: &'a Turns<N>,
    me: usize,
    asked: bool,
}

impl<'a, const N: usize> Future for Waiting<'a, N> {
    type Output = Turn<'a, N>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Turn<'a, N>> {
        let (turns, me) = (self.turns, self.me);
        let state = &turns.lanes[me];
        if !self.asked {
            assert!(
                state.compare_exchange(IDLE, WAITING, SeqCst, SeqCst).is_ok(),
                "turn: lane {me} asked for a second turn before its first ended"
            );
            self.asked = true;
        }
        turns.wakers[me].register(cx.waker());
        let granted =
            state.load(SeqCst) == GRANTED || (turns.free.compare_exchange(true, false, SeqCst, SeqCst).is_ok());
        if !granted {
            return Poll::Pending;
        }
        state.store(HOLDING, SeqCst);
        self.asked = false;
        Poll::Ready(Turn { turns, me })
    }
}

impl<const N: usize> Drop for Waiting<'_, N> {
    fn drop(&mut self) {
        if !self.asked {
            return;
        }
        let state = &self.turns.lanes[self.me];
        if state.compare_exchange(WAITING, IDLE, SeqCst, SeqCst).is_err() {
            // Granted between its last poll and now: the turn is this lane's to pass on.
            self.turns.pass_on(self.me);
            state.store(IDLE, SeqCst);
        }
    }
}

/// The resource is this lane's until the turn is dropped.
pub struct Turn<'a, const N: usize> {
    turns: &'a Turns<N>,
    me: usize,
}

impl<const N: usize> Drop for Turn<'_, N> {
    fn drop(&mut self) {
        self.turns.pass_on(self.me);
        self.turns.lanes[self.me].store(IDLE, SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use core::{
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use super::*;

    fn poll<F: Future>(f: Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    /// A lane that ends its turn and asks again at once waits behind one that
    /// asked while it held the turn.
    #[test]
    fn an_ending_turn_goes_to_the_lane_waiting() {
        let turns = Turns::<2>::new();
        let [a, b] = turns.lanes().unwrap();
        let Poll::Ready(held) = poll(pin!(a.turn())) else { panic!("a free resource is taken at once") };
        let mut waiting = pin!(b.turn());
        assert!(poll(waiting.as_mut()).is_pending());
        drop(held);
        let mut again = pin!(a.turn());
        assert!(poll(again.as_mut()).is_pending(), "a must not barge past b");
        let Poll::Ready(b_held) = poll(waiting) else { panic!("b was waiting") };
        drop(b_held);
        assert!(poll(again).is_ready());
    }

    /// Three lanes waiting behind a fourth are served in round robin after it.
    #[test]
    fn turns_go_round_robin() {
        let turns = Turns::<4>::new();
        let [a, b, c, d] = turns.lanes().unwrap();
        let Poll::Ready(held) = poll(pin!(b.turn())) else { panic!("free") };
        let (mut ta, mut tc, mut td) = (pin!(a.turn()), pin!(c.turn()), pin!(d.turn()));
        assert!(poll(ta.as_mut()).is_pending() && poll(tc.as_mut()).is_pending() && poll(td.as_mut()).is_pending());
        drop(held);
        assert!(poll(ta.as_mut()).is_pending(), "after b comes c");
        let Poll::Ready(c_held) = poll(tc) else { panic!("c is next after b") };
        drop(c_held);
        let Poll::Ready(d_held) = poll(td) else { panic!("then d") };
        drop(d_held);
        assert!(poll(ta).is_ready());
    }

    #[test]
    fn the_lanes_are_handed_out_once() {
        let turns = Turns::<3>::new();
        assert!(turns.lanes().is_some());
        assert!(turns.lanes().is_none());
    }

    #[test]
    #[should_panic(expected = "second turn")]
    fn a_lane_asks_for_one_turn_at_a_time() {
        let turns = Turns::<1>::new();
        let [a] = turns.lanes().unwrap();
        let _held = poll(pin!(a.turn()));
        let _ = poll(pin!(a.turn()));
    }

    /// A lane dropped while waiting withdraws; dropped after the turn was
    /// handed to it, it passes the turn on.
    #[test]
    fn a_withdrawn_lane_gives_its_turn_on() {
        let turns = Turns::<3>::new();
        let [a, b, c] = turns.lanes().unwrap();
        let Poll::Ready(held) = poll(pin!(a.turn())) else { panic!("free") };
        let mut tb = Box::pin(b.turn());
        let mut tc = pin!(c.turn());
        assert!(poll(tb.as_mut()).is_pending() && poll(tc.as_mut()).is_pending());
        drop(held); // granted to b, which never polls again
        drop(tb);
        assert!(poll(tc).is_ready(), "b's turn passed on to c");
        let Poll::Ready(_) = poll(pin!(b.turn())) else { panic!("b is idle again and the resource free") };
    }

    /// Three threads, one lane each, asking for a turn at the same instant
    /// every round, and some giving up while they wait: never two holders at
    /// once, and no lane left waiting for a turn nobody will hand it. The
    /// barrier makes every round the last: a stranded lane is woken by no
    /// later turn, and the round never ends.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn threads_contending_never_share_or_strand_a_turn() {
        extern crate std;
        use std::{
            sync::{
                Arc, Barrier,
                atomic::{AtomicUsize, Ordering},
            },
            task::Wake,
            thread,
            time::{Duration, Instant},
        };

        struct Unpark(thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        const ROUNDS: usize = 20_000;
        static HOLDERS: AtomicUsize = AtomicUsize::new(0);
        let turns: &'static Turns<3> = std::boxed::Box::leak(std::boxed::Box::new(Turns::new()));
        let deadline = Instant::now() + Duration::from_secs(20);
        let start = Arc::new(Barrier::new(3));
        let (done, finished) = std::sync::mpsc::channel();
        let threads: std::vec::Vec<_> = turns
            .lanes()
            .unwrap()
            .into_iter()
            .map(|lane| {
                let (start, done) = (Arc::clone(&start), done.clone());
                thread::spawn(move || {
                    let waker = Arc::new(Unpark(thread::current())).into();
                    let mut cx = Context::from_waker(&waker);
                    for round in 0..ROUNDS {
                        start.wait();
                        let mut waiting = pin!(lane.turn());
                        let held = loop {
                            if let Poll::Ready(held) = waiting.as_mut().poll(&mut cx) {
                                break Some(held);
                            }
                            // Every seventh request gives up after one wait.
                            if round % 7 == 3 {
                                break None;
                            }
                            // Only a wake re-polls: a lane nobody hands the turn sleeps to the deadline.
                            let left = deadline.checked_duration_since(Instant::now());
                            thread::park_timeout(left.expect("a waiting lane was never handed the turn"));
                        };
                        if let Some(held) = held {
                            assert_eq!(HOLDERS.fetch_add(1, Ordering::SeqCst), 0, "two holders at once");
                            core::hint::spin_loop();
                            HOLDERS.fetch_sub(1, Ordering::SeqCst);
                            drop(held);
                        }
                    }
                    done.send(()).unwrap();
                })
            })
            .collect();
        // A stranded lane holds every other thread at the barrier: no thread ends.
        for _ in 0..3 {
            let left = deadline.saturating_duration_since(Instant::now());
            finished.recv_timeout(left).expect("a lane was never handed its turn: the round never ended");
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    /// The last turn to end frees the resource for the next to ask.
    #[test]
    fn with_no_lane_waiting_the_resource_is_freed() {
        let turns = Turns::<2>::new();
        let [a, b] = turns.lanes().unwrap();
        let Poll::Ready(held) = poll(pin!(a.turn())) else { panic!("free") };
        drop(held);
        assert!(poll(pin!(b.turn())).is_ready());
    }
}
