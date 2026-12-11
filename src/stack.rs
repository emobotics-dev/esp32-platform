// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stacks painted before use and read later as a high-water mark: a second
//! core's ([`StackPaint`]) and the main one (`paint_main_stack`, on a chip).
//!
//! esp-hal leaves three things at the bottom of a second core's stack: its guard
//! word at `ESP_HAL_CONFIG_STACK_GUARD_OFFSET` (60 by default), which a
//! watchpoint guards, so it is never painted; and above it the core's entry
//! closure, which the starting core writes there for the new core to copy out
//! (on the S31 followed by a copy of the PMA table). That hand-off sits on the
//! paint, so a scan that stopped at the first touched word would read it as a
//! full stack. [`StackPaint::used`] skips it: the stack in use is the touched
//! words above the first untouched run.

use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

#[cfg(target_os = "none")]
mod main_stack;
#[cfg(target_os = "none")]
pub use main_stack::{main_stack_margin, main_stack_size, paint_main_stack};

/// The paint. Not zero, so a word a callee zeroed reads as touched, and not
/// esp-hal's guard value.
const PAINT: u32 = 0xA5A5_5A5A;

/// Bytes left unpainted at the bottom: esp-hal's guard word sits 60 bytes up
/// and painting it would disarm the watchpoint.
pub const GUARD_RESERVE: usize = 64;

/// A stack's paint: where it is, once painted. One per stack, in a static.
pub struct StackPaint {
    bottom: AtomicPtr<u32>,
    words: AtomicUsize,
}

impl StackPaint {
    /// Not painted yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { bottom: AtomicPtr::new(core::ptr::null_mut()), words: AtomicUsize::new(0) }
    }

    /// Paint the stack of `len` bytes at `bottom`, its lowest address, above
    /// [`GUARD_RESERVE`].
    ///
    /// # Safety
    /// `bottom` is valid for writes of `len` bytes, 4-aligned, for the rest of
    /// the program; nothing runs on it yet and nothing but its core ever will.
    pub unsafe fn paint(&self, bottom: *mut u32, len: usize) {
        let words = len / 4;
        for i in GUARD_RESERVE / 4..words {
            // SAFETY: inside the region the caller lends, which nothing uses yet.
            unsafe { bottom.add(i).write_volatile(PAINT) };
        }
        self.words.store(words, Ordering::Relaxed);
        self.bottom.store(bottom, Ordering::Release);
    }

    /// Bytes of the stack ever used, from the paint; `None` before [`paint`](Self::paint).
    #[must_use]
    pub fn used(&self) -> Option<usize> {
        let bottom = self.bottom.load(Ordering::Acquire);
        if bottom.is_null() {
            return None;
        }
        let words = self.words.load(Ordering::Relaxed);
        // SAFETY: `paint` was given this region for the rest of the program; reads only.
        let painted = |i: usize| unsafe { bottom.add(i).read_volatile() } == PAINT;
        let untouched = untouched_end(GUARD_RESERVE / 4, words, painted);
        Some(words.saturating_sub(untouched).saturating_mul(4))
    }
}

impl Default for StackPaint {
    fn default() -> Self {
        Self::new()
    }
}

/// The word above the first untouched run at or after `first`: below it lie the
/// hand-off and the paint no frame reached, from it up the stack in use. No
/// paint at all reads as a full stack.
fn untouched_end(first: usize, end: usize, painted: impl Fn(usize) -> bool) -> usize {
    let run = (first..end).find(|&i| painted(i));
    run.map_or(first, |start| (start..end).find(|&i| !painted(i)).unwrap_or(end))
}

/// The first of `first`, `first + step`, … below `end` that no longer holds the
/// paint, or `end` if all do: the deepest point a stack growing down reached.
#[cfg_attr(not(target_os = "none"), allow(dead_code, reason = "the main stack is a chip's"))]
fn first_touched(first: usize, end: usize, step: usize, painted: impl Fn(usize) -> bool) -> usize {
    (first..end).step_by(step).find(|&at| !painted(at)).unwrap_or(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = 1024;

    /// A painted stack and the memory under it, freed with it: the test is the program.
    struct Lent {
        bottom: *mut u32,
        paint: StackPaint,
    }

    impl Lent {
        fn words(&self) -> &[u32] {
            // SAFETY: the allocation `painted` made, alive until `drop`.
            unsafe { core::slice::from_raw_parts(self.bottom, LEN / 4) }
        }
    }

    impl Drop for Lent {
        fn drop(&mut self) {
            // SAFETY: `painted`'s allocation, freed once, after its last read.
            drop(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(self.bottom, LEN / 4)) });
        }
    }

    /// A stack painted, then `touch` applied through the pointer the paint
    /// holds, as the core running on it would.
    fn painted(touch: impl FnOnce(&mut [u32])) -> Lent {
        let bottom = Box::into_raw(vec![0xDEAD_BEEF_u32; LEN / 4].into_boxed_slice()).cast::<u32>();
        let lent = Lent { bottom, paint: StackPaint::new() };
        // SAFETY: an allocation this test alone uses, alive as long as `lent`.
        unsafe { lent.paint.paint(bottom, LEN) };
        // SAFETY: derived from the pointer the paint holds, which stays valid under it.
        touch(unsafe { core::slice::from_raw_parts_mut(bottom, LEN / 4) });
        lent
    }

    #[test]
    fn nothing_is_read_before_the_paint() {
        assert_eq!(StackPaint::new().used(), None);
    }

    #[test]
    fn an_untouched_stack_reads_empty() {
        let lent = painted(|_| {});
        assert_eq!(lent.paint.used(), Some(0));
    }

    #[test]
    fn the_guard_reserve_is_left_as_it_was() {
        let lent = painted(|_| {});
        assert!(lent.words()[..GUARD_RESERVE / 4].iter().all(|&w| w == 0xDEAD_BEEF));
        assert!(lent.words()[GUARD_RESERVE / 4..].iter().all(|&w| w == PAINT));
    }

    #[test]
    fn frames_from_the_top_count_as_used() {
        let lent = painted(|s| s[LEN / 4 - 25..].fill(7));
        assert_eq!(lent.paint.used(), Some(100));
    }

    #[test]
    fn the_hand_off_above_the_guard_is_not_use() {
        // The entry closure esp-hal parks on the bottom of the paint, and frames at the top.
        let lent = painted(|s| {
            s[GUARD_RESERVE / 4..GUARD_RESERVE / 4 + 6].fill(1);
            s[LEN / 4 - 25..].fill(7);
        });
        assert_eq!(lent.paint.used(), Some(100));
    }

    #[test]
    fn a_frame_that_skipped_a_word_still_counts_to_its_deepest_word() {
        let lent = painted(|s| {
            s[LEN / 4 - 40..].fill(7);
            s[LEN / 4 - 30] = PAINT;
        });
        assert_eq!(lent.paint.used(), Some(160));
    }

    #[test]
    fn no_paint_left_reads_as_a_full_stack() {
        let lent = painted(|s| s[GUARD_RESERVE / 4..].fill(7));
        assert_eq!(lent.paint.used(), Some(LEN - GUARD_RESERVE));
    }

    #[test]
    fn the_main_scan_stops_at_the_deepest_frame() {
        let stack = [PAINT, PAINT, 3, PAINT, 5];
        assert_eq!(first_touched(0, 5, 1, |i| stack[i] == PAINT), 2);
    }

    #[test]
    fn a_main_stack_all_paint_reads_as_unused_to_its_top() {
        assert_eq!(first_touched(64, 128, 4, |_| true), 128);
    }

    #[test]
    fn a_main_stack_touched_at_the_reserve_reads_as_full() {
        assert_eq!(first_touched(64, 128, 4, |_| false), 64);
    }
}
