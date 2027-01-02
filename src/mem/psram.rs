// SPDX-License-Identifier: MIT OR Apache-2.0
//! External PSRAM, private or on the global heap, and what is placed in it.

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
    /// For what is placed in the rest.
    pub heap: PsramHeap,
}

impl core::fmt::Debug for PsramSplit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PsramSplit")
            .field("private_base", &self.private.as_ptr())
            .field("private_len", &self.private.len())
            .field("global_free", &self.global_free)
            .field("heap", &self.heap)
            .finish()
    }
}

/// Why [`psram_split`] could not carve the region asked for. Nothing was
/// registered with the global heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsramSplitError {
    /// PSRAM did not map: the chip found none, or its initialisation failed.
    NotMapped,
    /// The reserve leaves nothing for the heap; `available` is all that mapped.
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
/// [`PsramSplitError::TooSmall`] if `reserve` leaves nothing of it ([`psram_map`] keeps it all
/// private).
pub fn psram_split(psram: PSRAM<'static>, config: PsramConfig, reserve: usize) -> Result<PsramSplit, PsramSplitError> {
    let (base, total) = esp_hal::psram::Psram::new(psram, config).raw_parts();
    if total == 0 {
        return Err(PsramSplitError::NotMapped);
    }
    // SAFETY: as in `psram_map`; the two halves are disjoint.
    let mapped = unsafe { core::slice::from_raw_parts_mut(base.cast::<MaybeUninit<u8>>(), total) };
    let (private, rest) = match mapped.split_at_mut_checked(reserve) {
        Some((private, rest)) if !rest.is_empty() => (private, rest),
        _ => return Err(PsramSplitError::TooSmall { available: total }),
    };
    // SAFETY: `rest` is `'static`, non-empty and nobody else's.
    unsafe {
        esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
            rest.as_mut_ptr().cast(),
            rest.len(),
            esp_alloc::MemoryCapability::External.into(),
        ));
    }
    let global_free = super::external_free();
    log::info!("PSRAM split: {} KiB private, {} KiB external free", reserve / 1024, global_free / 1024);
    Ok(PsramSplit { private, global_free, heap: PsramHeap(()) })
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
unsafe impl<T: ?Sized> PsramSafe for core::ptr::NonNull<T> {}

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

/// Proof that the global heap has its PSRAM region: only [`psram_split`] makes one, so what
/// takes one cannot run before. Without the region, an allocation that names PSRAM panics.
#[derive(Debug, Clone, Copy)]
pub struct PsramHeap(());

impl PsramHeap {
    /// [`psram_buffer`], for a caller that drops it.
    #[must_use]
    pub fn buffer(self, len: usize) -> PsramBuffer {
        psram_buffer(len)
    }

    /// A zeroed byte buffer for the program's life.
    #[must_use]
    pub fn bytes(self, len: usize) -> &'static mut [u8] {
        self.buffer(len).leak()
    }

    /// `value` for the program's life. It passes through the caller's stack: a large one
    /// takes [`psram_static!`](crate::psram_static) or [`Self::uninit`].
    #[must_use]
    pub fn leak<T: PsramSafe>(self, value: T) -> &'static mut T {
        Box::leak(psram_box(value))
    }

    /// [`Self::leak`] where the type's [`PsramSafe`] cannot be named, as behind another
    /// crate's generic trait.
    ///
    /// # Safety
    /// `T` holds no atomic inline.
    #[must_use]
    pub unsafe fn leak_unchecked<T>(self, value: T) -> &'static mut T {
        Box::leak(Box::new_in(value, ExternalMemory))
    }

    /// Room for a `T` for the program's life, to be written in place.
    #[must_use]
    pub fn uninit<T: PsramSafe>(self) -> &'static mut MaybeUninit<T> {
        Box::leak(Box::new_in(MaybeUninit::uninit(), ExternalMemory))
    }
}

/// The constant `$init`, in PSRAM for the program's life, copied there from flash without
/// passing through a stack frame.
///
/// ```rust, ignore
/// let station = esp32_platform::psram_static!(split.heap, Storage = Storage::new());
/// ```
#[macro_export]
macro_rules! psram_static {
    ($heap:expr, $t:ty = $init:expr) => {{
        const INIT: $t = $init;
        $heap.uninit::<$t>().write(INIT)
    }};
}
