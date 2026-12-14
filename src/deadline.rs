// SPDX-License-Identifier: MIT OR Apache-2.0
//! Periodic absolute deadlines and how late a wake for one came, in µs.
//!
//! The arithmetic of the monitor's latency probes, kept free of any
//! chip so the host tests it.

/// The next absolute deadline after one at `next` was served at `now`.
///
/// Resyncs instead of chasing a backlog: otherwise one long stall reports as
/// many small ones.
#[must_use]
pub fn next(next: u64, now: u64, period: u64) -> u64 {
    let following = next.saturating_add(period);
    if following < now { now.saturating_add(period) } else { following }
}

/// How late a wake for `deadline` came at `now`; an early wake is on time.
#[must_use]
pub fn lateness_us(deadline: u64, now: u64) -> u32 {
    u32::try_from(now.saturating_sub(deadline)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::{lateness_us, next};

    #[test]
    fn a_wake_inside_the_period_keeps_the_schedule() {
        assert_eq!(next(1_000, 1_300, 10_000), 11_000);
    }

    #[test]
    fn a_stall_past_the_next_deadline_resyncs_instead_of_counting_it_twice() {
        assert_eq!(next(1_000, 35_000, 10_000), 45_000);
    }

    #[test]
    fn lateness_is_the_wake_past_its_deadline() {
        assert_eq!(lateness_us(10_000, 10_250), 250);
        assert_eq!(lateness_us(10_000, 9_990), 0);
        assert_eq!(lateness_us(0, u64::MAX), u32::MAX);
    }
}
