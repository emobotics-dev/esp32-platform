// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console: the `log` backend, a ring no log call waits on, the one task
//! that drains it to the board's port, and the panic print.
//!
//! The chip's ports are here, UART0 and the ESP32-S3's USB-Serial-JTAG
//! ([`Transport`]). Which one a board uses, on which pins and at what baud rate,
//! is the board's: its BSP hands out the peripherals, the application passes
//! them to [`install`].
//!
//! A log line is formatted into a buffer of its core and interrupt context,
//! then copied into the ring whole or shed whole, so lines never interleave and
//! a log call never waits. A loss is marked on the port: [`markers::SHED`] for
//! lines shed, [`markers::DROP`] for bytes written over.
//!
//! The markers, the line format and the breadcrumb's layout build on the host,
//! where a harness imports them; the rest needs the `console` feature and a chip.

#[cfg(any(test, all(target_os = "none", feature = "console", feature = "esp32s3")))]
mod backlog;
#[cfg(any(test, all(target_os = "none", feature = "console")))]
pub mod crumb;
#[cfg(any(test, all(target_os = "none", feature = "console")))]
pub mod filter;
#[cfg(any(test, all(target_os = "none", feature = "console")))]
mod flush;
#[cfg(any(test, all(target_os = "none", feature = "console")))]
pub mod line;
#[cfg(any(test, all(target_os = "none", feature = "console")))]
mod ring;
#[cfg(any(test, all(target_os = "none", feature = "console")))]
pub mod tap;

#[cfg(all(target_os = "none", feature = "console"))]
mod context;
#[cfg(all(target_os = "none", feature = "console"))]
mod logger;
#[cfg(all(target_os = "none", feature = "console"))]
mod panic;
#[cfg(all(target_os = "none", feature = "console"))]
mod queue;
#[cfg(all(target_os = "none", feature = "console"))]
mod transport;

#[cfg(any(test, all(target_os = "none", feature = "console")))]
pub use self::{crumb::Crumb as PanicCrumb, tap::Tap};
#[cfg(all(target_os = "none", feature = "console"))]
pub use self::{
    logger::init,
    panic::{on_panic, take_panic_breadcrumb},
    queue::{NESTED_MARK, RecordError, flushed, nested_lines, send_line, send_record, set_tap},
    transport::{InstallError, Rx, Transport, install},
};

/// Line prefixes and suffixes a harness keys on.
pub mod markers {
    /// Begins the line a firmware names its image by, the first of a boot:
    /// [`crate::identity::Line`].
    pub const IDENTITY: &str = "identity:";

    /// Begins the mark of a ring overrun, written past the ring; ` <n>B]` follows.
    pub const DROP: &str = "[CONSOLE-DROP";

    /// Begins the mark of lines shed whole because the ring was full; ` <n>B]` follows.
    pub const SHED: &str = "[CONSOLE-SHED";

    /// Begins the mark of bytes no host read off a USB port; ` <n>B]` follows.
    pub const UNREAD: &str = "[CONSOLE-UNREAD";

    /// Ends a line cut at the console's line buffer.
    pub const TRUNC: &str = "[CONSOLE-TRUNC]";

    /// A `debug` line `init` logs: present exactly when the filter passes `debug`.
    pub const DBG_SELFTEST: &str = "[dbg-selftest]";

    /// Begins the line an application logs at boot for the previous run's breadcrumb.
    pub const PREV_PANIC: &str = "[bc] previous panic";
}
