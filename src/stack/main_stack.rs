// SPDX-License-Identifier: MIT OR Apache-2.0
//! The main stack, painted by its own code before it is used deeply.
//!
//! `esp_rtos::stack_usage` reports heap-allocated task stacks only; the main
//! stack is linker-provided (`.stack`) and already in use when the scheduler
//! starts, so nothing reports it unless it is painted early. A margin read off
//! `.stack`'s size is not a margin: on these chips the region is the linker's
//! slack, and only a reading separates a comfortable build from one that faults.

use core::sync::atomic::{AtomicBool, Ordering};

use super::{GUARD_RESERVE, PAINT, first_touched};

/// Left unpainted below the stack pointer, for the painting loop's own frame.
const BELOW_SP: usize = 256;

/// Whether [`paint_main_stack`] ran, so [`main_stack_margin`] never reports a
/// number read off memory nobody painted.
static PAINTED: AtomicBool = AtomicBool::new(false);

fn bounds() -> (usize, usize) {
    unsafe extern "C" {
        static _stack_start_cpu0: u32;
        static _stack_end_cpu0: u32;
    }
    (&raw const _stack_end_cpu0 as usize, &raw const _stack_start_cpu0 as usize)
}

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

/// Paint the main stack below the stack pointer.
///
/// The top of the paint is the stack pointer, not a constant: how deep the boot
/// path already is differs per chip and per entry macro. Nor is it a local's
/// address: inlined into its caller, a local sits wherever that frame puts it
/// (on the ESP32-S31, 2 KiB above `sp` in the embassy main task), and painting
/// up to it overwrote the live frame below. `inline(never)` keeps this frame the
/// deepest live one. Call it first in `main`, before `esp_hal::init` routes any
/// interrupt: the sweep writes below the stack pointer, where an interrupt frame
/// would otherwise land.
#[inline(never)]
pub fn paint_main_stack() {
    let (bottom, top) = bounds();
    let sp = stack_pointer();
    if !(bottom..top).contains(&sp) {
        return;
    }
    for addr in (first_word(bottom)..sp.saturating_sub(BELOW_SP)).step_by(4) {
        // SAFETY: a 4-byte-aligned word inside the linker's `.stack`, above the
        // guard word and below the stack pointer, with the margin under it for
        // this loop's own frame; no interrupt is routed yet.
        unsafe { (addr as *mut u32).write_volatile(PAINT) };
    }
    PAINTED.store(true, Ordering::Release);
}

/// Bytes between the bottom of the main stack and its deepest use so far, or
/// `None` if it was never painted.
///
/// A high-water mark: it only falls. A callee that wrote the paint value itself reads
/// as untouched, which can only overstate the margin by the words that held it.
#[must_use]
pub fn main_stack_margin() -> Option<usize> {
    if !PAINTED.load(Ordering::Acquire) {
        return None;
    }
    let (bottom, top) = bounds();
    // SAFETY: inside the linker's `.stack`, read-only.
    let painted = |addr: usize| unsafe { (addr as *const u32).read_volatile() } == PAINT;
    Some(first_touched(first_word(bottom), top, 4, painted).saturating_sub(bottom))
}

/// The main stack's size: `.stack`, as linked.
#[must_use]
pub fn main_stack_size() -> usize {
    let (bottom, top) = bounds();
    top.saturating_sub(bottom)
}

/// The lowest word painted: the first aligned one above [`GUARD_RESERVE`].
fn first_word(bottom: usize) -> usize {
    bottom.saturating_add(GUARD_RESERVE + 3) & !3
}
