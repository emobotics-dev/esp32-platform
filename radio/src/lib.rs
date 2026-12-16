// SPDX-License-Identifier: MIT OR Apache-2.0
//! The chip's radio, as every application on it needs it.
//!
//! - `ble` (feature `ble`): the controller, sized for what runs on it, and its address.
//! - `wifi` (feature `wifi`): a network hosted or joined, and kept, with an IP stack on it.
//!
//! The rule for what belongs here is `esp32-platform`'s: it may know the chip,
//! and neither a board nor an application.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects))]
// The Wi-Fi's owners are embassy tasks, whose `nightly` macro names their futures so.
#![cfg_attr(all(target_os = "none", feature = "wifi"), feature(impl_trait_in_assoc_type))]

#[cfg(target_os = "none")]
use esp_rtos as _;

#[cfg(any(test, feature = "ble"))]
pub mod ble;
#[cfg(any(test, all(target_os = "none", feature = "wifi")))]
pub mod wifi;
