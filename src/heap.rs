// SPDX-License-Identifier: MIT OR Apache-2.0
//! How full the global heap's internal regions got.
//!
//! `esp-alloc`'s own `max_usage` sums every region, PSRAM included, so it cannot
//! say how full internal RAM got, which is the scarce one.

use core::sync::atomic::{AtomicUsize, Ordering};

/// The most internal-region bytes seen in use by [`sample`].
static INTERNAL_MAX: AtomicUsize = AtomicUsize::new(0);

/// Record the internal regions' current use, keeping the largest seen.
///
/// A high-water mark is only as good as the moments it is taken: call it where
/// the peak plausibly is, such as after the radio is up and at each session end.
/// [`monitor`](crate::monitor)'s report takes one too.
pub fn sample() {
    let stats = esp_alloc::HEAP.stats();
    let internal: usize = stats
        .region_stats
        .iter()
        .flatten()
        .filter(|r| !r.capabilities.contains(esp_alloc::MemoryCapability::External))
        .map(|r| r.used)
        .sum();
    INTERNAL_MAX.fetch_max(internal, Ordering::Relaxed);
}

/// The internal regions' high-water mark over every [`sample`] so far.
#[must_use]
pub fn internal_high_water() -> usize {
    INTERNAL_MAX.load(Ordering::Relaxed)
}
