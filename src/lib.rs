// SPDX-License-Identifier: MIT OR Apache-2.0
//! What every ESP32 application needs beside its board.
//!
//! The rule for what belongs here: it may know the chip, and neither a board nor
//! an application. An application depends on this and on its board's BSP; a BSP
//! does not depend on this.
//!
//! - [`console`]: the `log` backend, drained to the board's port, and the panic print (feature `console`); its markers.
//! - [`crash`]: the crashes a board survived, kept until someone has seen them.
//! - [`identity`]: the image's descriptor and the one line it names itself by.
//! - `build_mark` (feature `build-mark`): the commit in that descriptor, from an application's build script.
//! - [`turn`]: turns at one resource, first come first served, for a fixed set of users.
//! - [`trng`]: a sample of the TRNG's words, printed for a host to judge their entropy.
//! - [`stack`]: stacks painted before use and read as a high-water mark: a second core's and the main one.
//! - `monitor` (feature `monitor`): scheduling latency, heap regions and stacks, reported.
//! - `heap` (feature `monitor`): how full the global heap's internal regions got.
//! - `flash` (feature `flash`): the flash raised to QIO, whichever bootloader was written.
//! - `mem` (features `heap`, `psram`): the global heap's DRAM regions, PSRAM, DMA-safe buffers.
//! - `app_core` (feature `app-core`): an executor on the second core.
//! - `watchdog` (feature `watchdog`): the RTC watchdog, fed by an executor.
//! - `aes` (feature `aes`): one-block AES-128 on the accelerator.
//! - `ppa` (feature `ppa`): the ESP32-S31's pixel engine; `ppa::lvgl` (feature `ppa-lvgl`) behind LVGL's draw unit.
//! - `radio` (features `wifi`, `ble`): a Wi-Fi network with an IP stack on it; the BLE controller.
//! - `rmt` (feature `rmt`): a 1-Wire bus with DS18B20 thermometers; an SK6812 LED strip.
//! - [`must_spawn!`]: spawn a task or panic, naming it.

// `build_mark` and `radio::wifi::key` run in a build script, on the host.
#![cfg_attr(not(any(test, all(any(feature = "build-mark", feature = "wifi-key"), not(target_os = "none")))), no_std)]
#![warn(clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects))]
#![cfg_attr(target_arch = "xtensa", feature(asm_experimental_arch))]
// These features have embassy tasks, whose `nightly` macro names their futures so.
#![cfg_attr(
    all(target_os = "none", any(feature = "console", feature = "watchdog", feature = "wifi")),
    feature(impl_trait_in_assoc_type)
)]
// `mem::PsramSafe`: an auto trait with a negative impl for `Atomic<T>`.
#![cfg_attr(feature = "psram", feature(auto_traits, negative_impls, generic_atomic))]

// Feature-only: `rtos-trace` turns on esp-rtos's scheduler hooks, which `monitor`
// implements, `ppa` its semaphores, and the radio runs on it; nothing here names it.
#[cfg(any(feature = "rtos-trace", feature = "ppa", feature = "wifi", feature = "ble"))]
use esp_rtos as _;

#[cfg(feature = "aes")]
pub mod aes;
#[cfg(feature = "app-core")]
pub mod app_core;
#[cfg(all(feature = "build-mark", not(target_os = "none")))]
pub mod build_mark;
pub mod console;
pub mod crash;
pub mod deadline;
#[cfg(all(feature = "flash", any(feature = "esp32s3", feature = "esp32s31")))]
pub mod flash;
#[cfg(feature = "monitor")]
pub mod heap;
pub mod identity;
#[cfg(feature = "heap")]
pub mod mem;
#[cfg(feature = "monitor")]
pub mod monitor;
#[cfg(any(test, all(feature = "ppa", feature = "esp32s31")))]
pub mod ppa;
#[cfg(any(test, feature = "wifi", feature = "wifi-key", feature = "ble"))]
pub mod radio;
#[cfg(any(test, feature = "rmt"))]
pub mod rmt;
pub mod stack;
pub mod trng;
pub mod turn;
#[cfg(feature = "watchdog")]
pub mod watchdog;

// For `init_heap_sized!`, which names them at the caller's site.
// Link-only: the reclaimed region `init_heap_sized!` takes needs the bootloader crate.
#[cfg(feature = "heap")]
use esp_bootloader_esp_idf as _;
#[cfg(feature = "heap")]
#[doc(hidden)]
pub use {esp_alloc, esp_hal};

/// Spawn `$task` on `$spawner`, panicking with its name if the task's pool is
/// full: embassy-executor 0.10 dropped `Spawner::must_spawn`.
#[macro_export]
macro_rules! must_spawn {
    ($spawner:expr, $task:expr) => {
        $spawner.spawn($task.unwrap_or_else(|e| ::core::panic!(concat!("spawn ", stringify!($task), ": {:?}"), e)))
    };
}
