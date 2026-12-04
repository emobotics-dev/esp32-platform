// SPDX-License-Identifier: MIT OR Apache-2.0
//! What every ESP32 application needs beside its board.
//!
//! The rule for what belongs here: it may know the chip, and neither a board nor
//! an application. An application depends on this and on its board's BSP; a BSP
//! does not depend on this.
//!
//! - [`crash`]: the crashes a board survived, kept until someone has seen them.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects))]

pub mod crash;
