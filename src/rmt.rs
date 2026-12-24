// SPDX-License-Identifier: MIT OR Apache-2.0
//! Drivers whose pulses the RMT times: a 1-Wire bus with its DS18B20 thermometers.
//!
//! A driver takes channels, not the peripheral. Which channels and how much
//! channel RAM each gets is the board's to say. The channels come from an `Rmt`
//! clocked at [`CLOCK`], which every timing here counts in.

#[cfg(target_os = "none")]
use esp_hal::time::Rate;

pub mod onewire;

/// The RMT source clock the drivers' timings are written against.
#[cfg(target_os = "none")]
pub const CLOCK: Rate = Rate::from_mhz(80);
