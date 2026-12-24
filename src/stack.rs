// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stacks painted before use and read later as a high-water mark: a second
//! core's ([`StackPaint`]) and the main one (`paint_main_stack`, on a chip).
//!
//! esp-hal leaves two things at the bottom of a second core's stack: its guard
//! word at `ESP_HAL_CONFIG_STACK_GUARD_OFFSET` (60 by default), which a
//! watchpoint guards, so it is never painted; and above it the core's entry
//! closure, copied there for the new core to take (on the S31 followed by the
//! PMA table). No reading can tell where that hand-off ends: bytes it never
//! wrote keep any paint under them. So the core paints its own stack once it
//! runs ([`StackPaint::paint_own`]), over the hand-off it no longer needs.

use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

#[cfg(target_os = "none")]
mod main_stack;
#[cfg(target_os = "none")]
pub use main_stack::{main_stack_margin, main_stack_size, paint_main_stack};

/// The paint. Not zero, so a word a callee zeroed reads as touched, and not
/// esp-hal's guard value.
const PAINT: u32 = 0xA5A5_5A5A;

/// Where esp-hal puts its guard word: its `stack-guard-offset`, read as its build reads it.
const GUARD_OFFSET: usize = match option_env!("ESP_HAL_CONFIG_STACK_GUARD_OFFSET") {
    None => 60,
    Some(offset) => match usize::from_str_radix(offset, 10) {
        Ok(offset) => offset,
        Err(_) => panic!("ESP_HAL_CONFIG_STACK_GUARD_OFFSET is no decimal number"),
    },
};

/// Bytes left unpainted at the bottom, through esp-hal's guard word: a write to
/// it is what the watchpoint reports. An application asserts that this reaches
/// `STACK_GUARD_END` where its esp-hal has it.
pub const GUARD_RESERVE: usize = GUARD_OFFSET + size_of::<u32>();

/// Left unpainted below the stack pointer, for the painting loop's own frame
/// and the register spill under it.
#[cfg_attr(not(target_os = "none"), allow(dead_code, reason = "a chip's stack pointer"))]
const BELOW_SP: usize = 256;

#[cfg(target_os = "none")]
fn stack_pointer() -> usize {
    let sp: usize;
    #[cfg(target_arch = "riscv32")]
    // SAFETY: reads a register, touches no memory.
    unsafe {
        core::arch::asm!("mv {0}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    #[cfg(target_arch = "xtensa")]
    // SAFETY: reads a register, touches no memory.
    unsafe {
        core::arch::asm!("mov {0}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    sp
}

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

    /// Paint the stack of `len` bytes at `bottom`, its lowest address, from
    /// [`GUARD_RESERVE`] up to 256 bytes under the stack pointer. Call it on the
    /// core that runs on this stack, first in its entry: the hand-off below is
    /// dead by then, and only this core reads the stack pointer that bounds it.
    ///
    /// # Safety
    /// `bottom` is valid for writes of `len` bytes, 4-aligned, for the rest of
    /// the program; it is the calling core's stack and nothing but that core uses it.
    ///
    /// # Panics
    /// If the stack pointer is not inside the stack: the caller is on another one.
    #[cfg(target_os = "none")]
    #[inline(never)]
    pub unsafe fn paint_own(&self, bottom: *mut u32, len: usize) {
        // SAFETY: the caller's contract, with the limit under this frame.
        unsafe { self.paint_below(bottom, len, stack_pointer().saturating_sub(BELOW_SP)) };
    }

    /// Paint the words of `bottom..bottom + len` above [`GUARD_RESERVE`] and below `limit`.
    ///
    /// # Safety
    /// As [`paint_own`](Self::paint_own); nothing lives below `limit`.
    #[cfg(any(target_os = "none", test))]
    unsafe fn paint_below(&self, bottom: *mut u32, len: usize, limit: usize) {
        let words = len / 4;
        let offset = limit.checked_sub(bottom as usize).filter(|&o| o <= len);
        let Some(end) = offset.map(|o| o / 4) else {
            panic!("stack: the stack pointer {limit:#x} is outside the stack at {bottom:p}");
        };
        for i in GUARD_RESERVE / 4..end {
            // SAFETY: inside the region the caller lends, below its live frames.
            unsafe { bottom.add(i).write_volatile(PAINT) };
        }
        self.words.store(words, Ordering::Relaxed);
        self.bottom.store(bottom, Ordering::Release);
    }

    /// Bytes of the stack ever used, from the paint; `None` before it.
    /// A high-water mark: the deepest word no longer holding the paint, up to the top.
    #[must_use]
    pub fn used(&self) -> Option<usize> {
        let bottom = self.bottom.load(Ordering::Acquire);
        if bottom.is_null() {
            return None;
        }
        let words = self.words.load(Ordering::Relaxed);
        // SAFETY: `paint_below` was given this region for the rest of the program; reads only.
        let painted = |i: usize| unsafe { bottom.add(i).read_volatile() } == PAINT;
        let deepest = first_touched(GUARD_RESERVE / 4, words, 1, painted);
        Some(words.saturating_sub(deepest).saturating_mul(4))
    }

    /// The painted stack's size in bytes; `None` before the paint.
    #[must_use]
    pub fn size(&self) -> Option<usize> {
        let painted = !self.bottom.load(Ordering::Acquire).is_null();
        painted.then(|| self.words.load(Ordering::Relaxed).saturating_mul(4))
    }
}

impl Default for StackPaint {
    fn default() -> Self {
        Self::new()
    }
}

/// The first of `first`, `first + step`, … below `end` that no longer holds the
/// paint, or `end` if all do: the deepest point a stack growing down reached.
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

    /// A stack holding `before` (the hand-off), painted up to `limit` words, then
    /// `touch` applied through the pointer the paint holds, as its core would.
    fn painted(before: impl FnOnce(&mut [u32]), limit: usize, touch: impl FnOnce(&mut [u32])) -> Lent {
        let bottom = Box::into_raw(vec![0xDEAD_BEEF_u32; LEN / 4].into_boxed_slice()).cast::<u32>();
        let lent = Lent { bottom, paint: StackPaint::new() };
        // SAFETY: derived from the allocation, which stays valid under `lent`.
        before(unsafe { core::slice::from_raw_parts_mut(bottom, LEN / 4) });
        // SAFETY: an allocation this test alone uses, alive as long as `lent`.
        unsafe { lent.paint.paint_below(bottom, LEN, bottom as usize + limit * 4) };
        // SAFETY: derived from the pointer the paint holds, which stays valid under it.
        touch(unsafe { core::slice::from_raw_parts_mut(bottom, LEN / 4) });
        lent
    }

    /// Painted to the top, then `touch`.
    fn painted_full(touch: impl FnOnce(&mut [u32])) -> Lent {
        painted(|_| {}, LEN / 4, touch)
    }

    #[test]
    fn nothing_is_read_before_the_paint() {
        assert_eq!(StackPaint::new().used(), None);
        assert_eq!(StackPaint::new().size(), None);
    }

    #[test]
    fn an_untouched_stack_reads_empty() {
        let lent = painted_full(|_| {});
        assert_eq!(lent.paint.used(), Some(0));
        assert_eq!(lent.paint.size(), Some(LEN));
    }

    #[test]
    fn the_guard_reserve_is_left_as_it_was() {
        let lent = painted_full(|_| {});
        assert!(lent.words()[..GUARD_RESERVE / 4].iter().all(|&w| w == 0xDEAD_BEEF));
        assert!(lent.words()[GUARD_RESERVE / 4..].iter().all(|&w| w == PAINT));
    }

    #[test]
    fn the_frame_above_the_limit_counts_as_used() {
        let lent = painted(|_| {}, LEN / 4 - 16, |_| {});
        assert_eq!(lent.paint.used(), Some(64));
    }

    #[test]
    fn frames_from_the_top_count_as_used() {
        let lent = painted_full(|s| s[LEN / 4 - 25..].fill(7));
        assert_eq!(lent.paint.used(), Some(100));
    }

    #[test]
    fn a_hand_off_with_gaps_of_paint_is_painted_over() {
        // An entry closure with bytes it never wrote: they kept an earlier paint.
        let first = GUARD_RESERVE / 4;
        let lent = painted(
            |s| {
                s[first..first + 20].fill(1);
                s[first + 4..first + 8].fill(PAINT);
            },
            LEN / 4,
            |s| s[LEN / 4 - 25..].fill(7),
        );
        assert_eq!(lent.paint.used(), Some(100));
    }

    #[test]
    fn a_frame_that_skipped_a_word_still_counts_to_its_deepest_word() {
        let lent = painted_full(|s| {
            s[LEN / 4 - 40..].fill(7);
            s[LEN / 4 - 30] = PAINT;
        });
        assert_eq!(lent.paint.used(), Some(160));
    }

    #[test]
    fn no_paint_left_reads_as_a_full_stack() {
        let lent = painted_full(|s| s[GUARD_RESERVE / 4..].fill(7));
        assert_eq!(lent.paint.used(), Some(LEN - GUARD_RESERVE));
    }

    #[test]
    #[should_panic(expected = "outside the stack")]
    fn a_stack_pointer_outside_the_stack_is_refused() {
        drop(painted(|_| {}, LEN / 4 + 1, |_| {}));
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
