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
//!   with the global heap, for [`psram_box`], [`psram_vec`] and [`psram_buffer`].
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
pub use psram::*;

#[cfg(feature = "psram")]
mod psram {
    use core::mem::MaybeUninit;

    use allocator_api2::{boxed::Box, vec::Vec};
    use esp_alloc::ExternalMemory;
    use esp_hal::{peripherals::PSRAM, psram::PsramConfig};

    /// Map PSRAM and return the whole region as a private slice: nothing is
    /// registered with the global heap. `config` is the board's: its PSRAM's
    /// size and timing, `PsramConfig::default()` where autodetection suffices.
    ///
    /// Taking `PSRAM` by value makes the once-only mapping a type-level
    /// guarantee, as it does for [`psram_split`]: only one of them can run.
    #[must_use]
    pub fn psram_map(psram: PSRAM<'static>, config: PsramConfig) -> &'static mut [MaybeUninit<u8>] {
        let (base, total) = esp_hal::psram::Psram::new(psram, config).raw_parts();
        log::info!("PSRAM mapped: {} KiB private", total / 1024);
        // SAFETY: the mapping is exclusive and `'static`: `Psram` has no `Drop`,
        // and consuming `PSRAM` makes this the only one.
        unsafe { core::slice::from_raw_parts_mut(base.cast::<MaybeUninit<u8>>(), total) }
    }

    /// A private PSRAM region, and what the rest left free on the global heap.
    pub struct PsramSplit {
        /// For a foreign allocator, at the large-aligned mapping base. Never
        /// part of the global heap, so nothing else hands it out.
        pub private: &'static mut [MaybeUninit<u8>],
        /// External heap free right after the rest was registered, in bytes.
        pub global_free: usize,
    }

    impl core::fmt::Debug for PsramSplit {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("PsramSplit")
                .field("private_base", &self.private.as_ptr())
                .field("private_len", &self.private.len())
                .field("global_free", &self.global_free)
                .finish()
        }
    }

    /// Why [`psram_split`] could not carve the region asked for. Nothing was
    /// registered with the global heap.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PsramSplitError {
        /// PSRAM did not map: the chip found none, or its initialisation failed.
        NotMapped,
        /// PSRAM mapped smaller than the reserve; `available` is all of it.
        TooSmall { available: usize },
    }

    /// Map PSRAM, keep `reserve` bytes at its base private, and register the
    /// rest with the global heap. `config` as for [`psram_map`].
    ///
    /// The global part then serves the whole crate graph's plain allocations
    /// once internal DRAM runs out, not only [`psram_box`] and [`psram_vec`].
    ///
    /// # Errors
    /// [`PsramSplitError::NotMapped`] if PSRAM does not map;
    /// [`PsramSplitError::TooSmall`] if it maps smaller than `reserve`.
    pub fn psram_split(
        psram: PSRAM<'static>,
        config: PsramConfig,
        reserve: usize,
    ) -> Result<PsramSplit, PsramSplitError> {
        let (base, total) = esp_hal::psram::Psram::new(psram, config).raw_parts();
        if total == 0 {
            return Err(PsramSplitError::NotMapped);
        }
        // SAFETY: as in `psram_map`; the two halves are disjoint.
        let mapped = unsafe { core::slice::from_raw_parts_mut(base.cast::<MaybeUninit<u8>>(), total) };
        let Some((private, rest)) = mapped.split_at_mut_checked(reserve) else {
            return Err(PsramSplitError::TooSmall { available: total });
        };
        let global_free = if rest.is_empty() {
            0
        } else {
            // SAFETY: `rest` is `'static`, non-empty and nobody else's.
            unsafe {
                esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
                    rest.as_mut_ptr().cast(),
                    rest.len(),
                    esp_alloc::MemoryCapability::External.into(),
                ));
            }
            super::external_free()
        };
        log::info!("PSRAM split: {} KiB private, {} KiB external free", reserve / 1024, global_free / 1024);
        Ok(PsramSplit { private, global_free })
    }

    /// A type that holds no atomic inline, so it may live in PSRAM: atomic
    /// read-modify-write misbehaves on PSRAM addresses on the ESP32 and ESP32-S3.
    ///
    /// An auto trait, as `Send` is: a type embedding an `Atomic*`, directly or
    /// through `Arc` or a lock, is rejected at compile time. A pointer or a
    /// reference to an atomic elsewhere is fine.
    ///
    /// # Safety
    /// Implement or negative-implement it only to reflect that hazard.
    pub unsafe auto trait PsramSafe {}

    // Every atomic aliases `Atomic<T>`; a negative impl may not name the aliases.
    impl<T> !PsramSafe for core::sync::atomic::Atomic<T> {}
    unsafe impl<T: ?Sized> PsramSafe for &T {}
    unsafe impl<T: ?Sized> PsramSafe for &mut T {}
    unsafe impl<T: ?Sized> PsramSafe for *const T {}
    unsafe impl<T: ?Sized> PsramSafe for *mut T {}

    /// `value`, in PSRAM.
    pub fn psram_box<T: PsramSafe>(value: T) -> Box<T, ExternalMemory> {
        Box::new_in(value, ExternalMemory)
    }

    /// A vector with room for `capacity` elements in PSRAM.
    #[must_use]
    pub fn psram_vec<T: PsramSafe>(capacity: usize) -> Vec<T, ExternalMemory> {
        Vec::with_capacity_in(capacity, ExternalMemory)
    }

    /// What [`psram_buffer`] returns, nameable without naming the allocator.
    pub type PsramBuffer = Vec<u8, ExternalMemory>;

    /// A zeroed byte buffer in PSRAM. A plain `vec!` reaches PSRAM only once
    /// DRAM is full, so this names it: for socket rings, TLS records and
    /// message buffers that would otherwise compete with the radio for DRAM.
    #[must_use]
    pub fn psram_buffer(len: usize) -> PsramBuffer {
        let mut v = Vec::with_capacity_in(len, ExternalMemory);
        v.resize(len, 0);
        v
    }
}
