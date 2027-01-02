// SPDX-License-Identifier: MIT OR Apache-2.0
//! The chip's radio.
//!
//! - `ble` (feature `ble`): the controller, sized for what runs on it, and its address.
//! - `wifi` (feature `wifi`): a network hosted or joined, and kept, with an IP stack on it.

#[cfg(any(test, feature = "ble"))]
pub mod ble;
#[cfg(any(test, feature = "wifi", feature = "wifi-key"))]
pub mod wifi;
