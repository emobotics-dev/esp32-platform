// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a board's firmware prints for this harness to judge a capture by:
//! `esp32-platform`'s constants, under the names this crate reads them by.

pub use esp32_platform::{
    console::markers::{
        DROP as CONSOLE_DROP, IDENTITY, SHED as CONSOLE_SHED, TRUNC as CONSOLE_TRUNC, UNREAD as CONSOLE_UNREAD,
    },
    crash::markers::PANIC,
};

/// What an ESP32's or ESP32-S3's ROM prints, in a loop, when flash holds no image
/// it can start.
pub const ROM_NO_IMAGE: &str = "invalid header:";
