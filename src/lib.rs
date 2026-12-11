// SPDX-License-Identifier: MIT OR Apache-2.0
//! What every ESP32 application needs beside its board.
//!
//! The rule for what belongs here: it may know the chip, and neither a board nor
//! an application. An application depends on this and on its board's BSP; a BSP
//! does not depend on this.
//!
//! - [`console`]: the markers a board's console prints for a host to judge a capture by.
//! - [`crash`]: the crashes a board survived, kept until someone has seen them.
//! - [`identity`]: the image's descriptor and the one line it names itself by.
//! - [`turn`]: turns at one resource, first come first served, for a fixed set of users.
//! - [`trng`]: a sample of the TRNG's words, printed for a host to judge their entropy.
//! - [`stack`]: a second core's stack, painted before it starts and read as a high-water mark.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects))]

pub mod console;
pub mod crash;
pub mod identity;
pub mod stack;
pub mod trng;
pub mod turn;
