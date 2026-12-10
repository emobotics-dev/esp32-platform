// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a board's firmware prints for this harness to judge a capture by.
//!
//! The crash markers are `esp32-platform`'s own. The console's and the
//! identity's are still printed by each BSP's console and repeated here.

pub use esp32_platform::crash::markers::{PANIC, shows_crash};

/// Begins the console's ring-overrun marker; ` <n>B]` follows.
pub const CONSOLE_DROP: &str = "[CONSOLE-DROP";

/// Ends a line the console cut at its line buffer.
pub const CONSOLE_TRUNC: &str = "[CONSOLE-TRUNC]";

/// Begins the line a firmware names its image by.
pub const IDENTITY: &str = "identity:";
