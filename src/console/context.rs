// SPDX-License-Identifier: MIT OR Apache-2.0
//! The line a log call formats into: one per core and interrupt context, never
//! on the caller's stack.
//!
//! A logger call reaches every stack on the board, interrupt handlers' included,
//! so a line held there would cost each of them [`LINE_CAP`].

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

use esp_hal::system::Cpu;
use heapless::String;

use super::line::LINE_CAP;

/// A buffer one context at a time may hold.
pub(super) struct Claimed<T> {
    /// Set by the context holding `buf`. Found set: a `Display` that logs, or a
    /// higher interrupt level preempting one that holds it.
    busy: AtomicBool,
    buf: UnsafeCell<T>,
}

// SAFETY: `buf` is only touched by the context that set `busy`.
unsafe impl<T: Send> Sync for Claimed<T> {}

impl<T> Claimed<T> {
    pub(super) const fn new(buf: T) -> Self {
        Self { busy: AtomicBool::new(false), buf: UnsafeCell::new(buf) }
    }

    /// `f` on the buffer, or `None` if another context holds it.
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        if self.busy.swap(true, Ordering::Acquire) {
            return None;
        }
        // SAFETY: `busy` was clear, so no other context holds the buffer.
        let r = f(unsafe { &mut *self.buf.get() });
        self.busy.store(false, Ordering::Release);
        Some(r)
    }
}

/// One context's line, formatted before it is copied into the ring.
pub(super) type Slot = Claimed<String<LINE_CAP>>;

/// Thread context and level-1 handlers: one line per core, because a thread
/// masks level 1 while it formats, so neither can take the line from the other.
static LOW: [Slot; Cpu::COUNT] = [const { Slot::new(String::new()) }; Cpu::COUNT];
/// Every higher level: a level that preempts one formatting here finds the line taken.
static HIGH: [Slot; Cpu::COUNT] = [const { Slot::new(String::new()) }; Cpu::COUNT];

/// `f` on the calling context's line buffer, or `None` if it is taken.
///
/// The context is the level of the handler running: 0 in a thread, also inside
/// a critical section. A thread masks level 1 while it formats, which also holds
/// off the scheduler's task switch, so neither can take its line.
pub(super) fn with_line<R>(f: impl FnOnce(&mut String<LINE_CAP>) -> R) -> Option<R> {
    let core = Cpu::current() as usize;
    match level::current() {
        0 => level::masking_level_1(|| LOW.get(core)?.with(f)),
        1 => LOW.get(core)?.with(f),
        _ => HIGH.get(core)?.with(f),
    }
}

#[cfg(target_arch = "xtensa")]
mod level {
    /// The interrupt level running: `PS.INTLEVEL`.
    pub(super) fn current() -> u32 {
        let ps: u32;
        // SAFETY: reads PS, touches no memory.
        unsafe { core::arch::asm!("rsr.ps {0}", out(reg) ps, options(nomem, nostack)) };
        ps & 0xF
    }

    /// `f` with level 1 masked, PS restored as it was after.
    pub(super) fn masking_level_1<R>(f: impl FnOnce() -> R) -> R {
        let saved: u32;
        // SAFETY: raises the level to 1, restored below.
        unsafe { core::arch::asm!("rsil {0}, 1", out(reg) saved, options(nomem, nostack)) };
        let r = f();
        // SAFETY: restores PS as read above.
        unsafe { core::arch::asm!("wsr.ps {0}", "rsync", in(reg) saved, options(nomem, nostack)) };
        r
    }
}

#[cfg(target_arch = "riscv32")]
mod level {
    /// The CLIC's encoding of interrupt level 1, the lowest a level field holds
    /// and what `mintthresh` takes to mask level 1 (esp-hal's `clic.rs`).
    const CLIC_LEVEL_1: usize = 0x1F;

    /// The interrupt level running, `mintstatus.mil`, decoded as esp-hal's
    /// `bits_to_prio` does. A critical section raises `mintthresh`, not this.
    pub(super) fn current() -> usize {
        let status: usize;
        // SAFETY: reads `mintstatus` (0xfb1), touches no memory.
        unsafe { core::arch::asm!("csrr {0}, 0xfb1", out(reg) status, options(nomem, nostack)) };
        let bits = (status >> 24) & 0xFF;
        if bits < CLIC_LEVEL_1 { 0 } else { (bits >> 5).saturating_add(1) }
    }

    /// `f` with level 1 masked. The threshold is only ever raised, and restored
    /// as it was: a critical section's higher one stays in force.
    pub(super) fn masking_level_1<R>(f: impl FnOnce() -> R) -> R {
        let saved: usize;
        // SAFETY: reads `mintthresh` (0x347), touches no memory.
        unsafe { core::arch::asm!("csrr {0}, 0x347", out(reg) saved, options(nomem, nostack)) };
        let masked = saved.max(CLIC_LEVEL_1);
        // SAFETY: raises the threshold to mask level 1, restored below.
        unsafe { core::arch::asm!("csrw 0x347, {0}", in(reg) masked, options(nomem, nostack)) };
        let r = f();
        // SAFETY: restores the threshold read above.
        unsafe { core::arch::asm!("csrw 0x347, {0}", in(reg) saved, options(nomem, nostack)) };
        r
    }
}
