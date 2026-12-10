// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a board's firmware prints for this harness to judge a capture by:
//! `esp32-platform`'s constants, under the names this crate reads them by.

pub use esp32_platform::{
    console::markers::{DROP as CONSOLE_DROP, IDENTITY, TRUNC as CONSOLE_TRUNC},
    crash::markers::PANIC,
};
