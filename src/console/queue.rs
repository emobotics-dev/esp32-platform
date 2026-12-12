// SPDX-License-Identifier: MIT OR Apache-2.0
//! The ring every console write goes into, and the signals between its
//! producers and the one task that drains it.
//!
//! A log line never waits: when the ring is full, it is shed whole and the
//! drain marks the loss. [`send_line`] and [`send_record`] wait for room
//! instead, so a dump paces itself to the port and loses nothing.

use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use embassy_sync::{blocking_mutex::Mutex, signal::Signal};
use esp_sync::RawMutex;

use super::{
    context::with_line,
    flush::EmptyHandshake,
    line,
    ring::{RING_SIZE, Ring},
    tap::{Tap, TapSlot},
};

/// The ring, under its own lock: a console write must not stall the other
/// core's unrelated work, as the global critical section would. Held for at
/// most two copies and some indices, never across an `.await`.
pub(super) static RING: Mutex<RawMutex, RefCell<Ring>> = Mutex::new(RefCell::new(Ring::new()));

/// `f` on the ring, or `None` when the ring is borrowed already: only code
/// re-entered from inside a borrow, by a panic there, finds it so. A borrow
/// that panicked instead would re-enter the panic path.
pub(super) fn with_ring<R>(f: impl FnOnce(&mut Ring) -> R) -> Option<R> {
    RING.lock(|r| r.try_borrow_mut().ok().map(|mut r| f(&mut r)))
}

/// Raised after every ring write, so the drain resumes when the ring was empty.
pub(super) static DRAIN: Signal<RawMutex, ()> = Signal::new();

/// Raised after every drain read, so a producer waiting for room retries.
pub(super) static SPACE: Signal<RawMutex, ()> = Signal::new();

/// Reported each time the drain finds the ring empty, all it took written.
pub(super) static EMPTY: EmptyHandshake<RawMutex> = EmptyHandshake::new();

/// Whether a drain runs, without which [`flushed`] could never return.
pub(super) static HAS_DRAIN: AtomicBool = AtomicBool::new(false);

/// The second reader of what the drain writes.
pub(super) static TAP: TapSlot<RawMutex> = TapSlot::new();

/// Written in place of a line whose context found its buffer taken.
pub const NESTED_MARK: &str = "[CONSOLE-NESTED]\r\n";
static NESTED: AtomicU32 = AtomicU32::new(0);

/// Registers `tap` to receive everything the drain writes to the port, from the
/// drain's next read on. Bytes written before are not replayed.
pub fn set_tap(tap: &'static dyn Tap) {
    TAP.set(tap);
}

/// Lines replaced by [`NESTED_MARK`] since boot.
pub fn nested_lines() -> u32 {
    NESTED.load(Ordering::Relaxed)
}

/// Wait until everything logged before this call has been written to the port.
///
/// Logging only queues a line; the drain writes it when its executor next runs.
/// A caller that must know its output left the board, such as a boot identity or
/// a synchronous program's report, awaits this. Without a drain it returns at once.
pub async fn flushed() {
    if !HAS_DRAIN.load(Ordering::Acquire) {
        return;
    }
    EMPTY.wait_until_empty(|| DRAIN.signal(())).await;
}

/// Mark a line lost to a nested context.
fn nested() {
    NESTED.fetch_add(1, Ordering::Relaxed);
    let _ = with_ring(|r| r.write_line(NESTED_MARK.as_bytes()));
}

/// Format a line and queue it, shed whole if the ring has no room. Never waits.
pub(super) fn push_line(level: &str, args: core::fmt::Arguments<'_>) {
    let now = embassy_time::Instant::now();
    let pushed = with_line(|line| {
        line::format_into(line, now.as_secs(), now.as_millis(), level, args);
        let _ = with_ring(|r| r.write_line(line.as_bytes()));
    });
    if pushed.is_none() {
        nested();
    }
    DRAIN.signal(());
}

/// One line at `INFO`, waiting for room rather than shedding it.
///
/// For a dump that must arrive whole, such as a CSV read back over the console.
/// Lossless against concurrent logging because a log line that does not fit is
/// shed rather than written over the oldest bytes.
pub async fn send_line(args: core::fmt::Arguments<'_>) {
    let now = embassy_time::Instant::now();
    loop {
        // Formatted afresh on each try, so no line waits in this future. Only a
        // whole line is written; LINE_CAP < RING_SIZE, so it fits once drained.
        let wrote = with_line(|line| {
            line::format_into(line, now.as_secs(), now.as_millis(), "INFO ", args);
            with_ring(|r| {
                let fits = r.free() >= line.len();
                if fits {
                    r.write(line.as_bytes());
                }
                fits
            })
            .unwrap_or(false)
        });
        match wrote {
            Some(true) => break,
            // A task cannot preempt itself: only a `Display` that logs finds the line taken.
            None => {
                nested();
                break;
            }
            // SPACE latches, so a drain read between the check and this wait still wakes it.
            Some(false) => SPACE.wait().await,
        }
    }
    DRAIN.signal(());
}

/// Why [`send_record`] refused a record. Nothing was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordError {
    /// Header, text and line end exceed the ring, so it could never fit whole.
    TooLong(usize),
    /// The text holds a CR or LF and would read as several lines.
    LineBreak,
}

/// One whole line of any length up to the ring, waiting for room like
/// [`send_line`]: for data records that must arrive complete.
///
/// No line buffer: header, `text` and line end go into the ring under one lock
/// once there is room for all of it, so nothing lands inside the record.
///
/// # Errors
///
/// [`RecordError`] when the record could never be written whole.
pub async fn send_record(text: &str) -> Result<(), RecordError> {
    if text.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err(RecordError::LineBreak);
    }
    let now = embassy_time::Instant::now();
    // Rebuilt for each try, so no copy waits in this future.
    let head = || line::header(now.as_secs(), now.as_millis(), "INFO ");
    let len = head().len().saturating_add(text.len()).saturating_add(2);
    if len > RING_SIZE {
        return Err(RecordError::TooLong(len));
    }
    loop {
        let head = head();
        let wrote = with_ring(|r| {
            let fits = r.free() >= len;
            if fits {
                r.write(head.as_bytes());
                r.write(text.as_bytes());
                r.write(b"\r\n");
            }
            fits
        })
        .unwrap_or(false);
        if wrote {
            DRAIN.signal(());
            return Ok(());
        }
        SPACE.wait().await;
    }
}
