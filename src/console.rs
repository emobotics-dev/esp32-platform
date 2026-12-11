// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a board's console prints for a host to judge a capture by.
//!
//! The console is still each BSP's. Its markers are defined here, where a
//! harness imports them.

/// Line prefixes and suffixes a harness keys on.
pub mod markers {
    /// Begins the line a firmware names its image by, the first of a boot:
    /// [`crate::identity::Line`].
    pub const IDENTITY: &str = "identity:";

    /// Begins the mark of a ring overrun, written past the ring; ` <n>B]` follows.
    pub const DROP: &str = "[CONSOLE-DROP";

    /// Begins the mark of lines shed whole because the ring was full; ` <n>B]` follows.
    pub const SHED: &str = "[CONSOLE-SHED";

    /// Ends a line cut at the console's line buffer.
    pub const TRUNC: &str = "[CONSOLE-TRUNC]";
}
