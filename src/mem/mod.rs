// SPDX-License-Identifier: MIT OR Apache-2.0
//! The global heap's DRAM regions, and external PSRAM.
//!
//! [`init_heap_sized!`](crate::init_heap_sized) registers the DRAM regions; the
//! sizes are a board's and an application's, so they come from the caller. PSRAM
//! is a separate, deliberate step (feature `psram`):
//!
//! - [`psram_map`] maps it and hands the whole region back as a private slice,
//!   for a foreign allocator such as LVGL's. Nothing reaches the global heap.
//! - [`psram_split`] carves a private region off the base and registers the rest
//!   with the global heap, for [`psram_box`], [`psram_vec`] and [`psram_buffer`]. Its
//!   [`PsramHeap`] places what lives as long as the program.
//!
//! Once a region carries external capability, every plain `Vec`, `Box` and
//! `String` in the crate graph may spill into it when internal DRAM runs out:
//! esp-alloc has no region only named allocations reach. Hence the split.
//!
//! esp-alloc's heap holds at most three regions, and a fourth `add_region`
//! panics: two DRAM regions and [`psram_split`]'s one.
//!
//! Caveats: atomics must not live in PSRAM ([`PsramSafe`] rejects them on the
//! checked path), and the ESP32 cannot DMA from it ([`assert_dma_capable`],
//! [`dma_buffer`]).

use allocator_api2::vec::Vec;
pub use esp_alloc::{AnyMemory, ExternalMemory, InternalMemory};

/// Register the global heap's DRAM regions at the sizes given: the region
/// reclaimed from the ROM's stack, plain DRAM, or both, in bytes.
///
/// ```rust, ignore
/// esp32_platform::init_heap_sized!(reclaimed: 50 * 1024, dram: 64 * 1024);
/// ```
///
/// A macro: `heap_allocator!` sizes a `static`, so the size must be a constant
/// at the call site. Call once, after `esp_hal::init` and before any allocation.
#[macro_export]
macro_rules! init_heap_sized {
    (reclaimed: $reclaimed:expr, dram: $dram:expr) => {{
        $crate::esp_alloc::heap_allocator!(#[$crate::esp_hal::ram(reclaimed)] size: $reclaimed);
        $crate::esp_alloc::heap_allocator!(size: $dram);
    }};
    (reclaimed: $reclaimed:expr) => {{
        $crate::esp_alloc::heap_allocator!(#[$crate::esp_hal::ram(reclaimed)] size: $reclaimed);
    }};
    (dram: $dram:expr) => {{
        $crate::esp_alloc::heap_allocator!(size: $dram);
    }};
}

/// Free bytes in the global heap's internal DRAM regions, right now.
///
/// A sum, not headroom: the regions fragment independently, so a large total
/// can hold no large block. To know whether an allocation will succeed, try it.
#[must_use]
pub fn internal_free() -> usize {
    esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::Internal.into())
}

/// Free bytes in the global heap's external (PSRAM) region, right now: zero
/// unless [`psram_split`] registered one. A sum, as [`internal_free`] is.
#[must_use]
pub fn external_free() -> usize {
    esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into())
}

/// A zeroed byte buffer in internal DRAM, which DMA reaches on every chip.
#[must_use]
pub fn dma_buffer(len: usize) -> Vec<u8, InternalMemory> {
    let mut v = Vec::with_capacity_in(len, InternalMemory);
    v.resize(len, 0);
    v
}

/// Debug-assert that DMA reaches `buf`: the ESP32 cannot DMA from PSRAM, and a
/// PSRAM buffer handed to SPI or I2S DMA corrupts silently.
#[cfg(feature = "esp32")]
#[inline]
pub fn assert_dma_capable(buf: &[u8]) {
    /// Where the ESP32 maps PSRAM for data, per its TRM.
    const PSRAM_DATA_WINDOW: core::ops::Range<usize> = 0x3F80_0000..0x3FC0_0000;
    let p = buf.as_ptr() as usize;
    debug_assert!(
        !PSRAM_DATA_WINDOW.contains(&p),
        "DMA buffer at {p:#x} lives in PSRAM, which the ESP32 cannot DMA from: take mem::dma_buffer"
    );
}

/// Debug-assert that DMA reaches `buf`: a no-op here, where DMA reaches PSRAM.
#[cfg(not(feature = "esp32"))]
#[inline]
pub fn assert_dma_capable(_buf: &[u8]) {}

#[cfg(feature = "psram")]
mod psram;
#[cfg(feature = "psram")]
pub use psram::*;
