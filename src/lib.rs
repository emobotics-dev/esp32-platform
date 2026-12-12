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
//! - [`turn`]: turns at one resource, first come first served, for a fixed set of users.
//! - [`trng`]: a sample of the TRNG's words, printed for a host to judge their entropy.
//! - [`stack`]: stacks painted before use and read as a high-water mark: a second core's and the main one.
//! - `monitor` (feature `monitor`): scheduling latency, heap regions and stacks, reported.
//! - `heap` (feature `monitor`): how full the global heap's internal regions got.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects))]
#![cfg_attr(target_arch = "xtensa", feature(asm_experimental_arch))]
// The console's drain is an embassy task, whose `nightly` macro names its future so.
#![cfg_attr(all(target_os = "none", feature = "console"), feature(impl_trait_in_assoc_type))]

// Feature-only: `rtos-trace` turns on esp-rtos's scheduler hooks, which
// `monitor` implements; nothing here names esp-rtos.
#[cfg(feature = "rtos-trace")]
use esp_rtos as _;

pub mod console;
pub mod crash;
#[cfg(feature = "monitor")]
pub mod heap;
pub mod identity;
#[cfg(feature = "monitor")]
pub mod monitor;
pub mod stack;
pub mod trng;
pub mod turn;
